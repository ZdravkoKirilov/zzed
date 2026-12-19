//! Zzed: Zed's end of `askpass::zzed_mcp_relay`. Connects the MCP connections that the
//! relay carries over its stdin and stdout to Zed's MCP socket.

use std::path::Path;

use anyhow::Result;
use collections::HashMap;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::io::BufReader;
use futures::stream::FuturesUnordered;
use futures::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _,
    FutureExt as _, StreamExt as _, select_biased,
};
use net::async_net::UnixStream;

/// Runs until the relay exits.
pub async fn forward(
    relay_output: impl AsyncRead + Unpin,
    mut relay_input: impl AsyncWrite + Unpin,
    socket: &Path,
) -> Result<()> {
    let (outgoing_tx, mut outgoing_rx) = unbounded::<String>();
    let mut lines = BufReader::new(relay_output).lines().fuse();
    let mut senders: HashMap<u64, UnboundedSender<String>> = HashMap::default();
    let mut connections = FuturesUnordered::new();
    loop {
        select_biased! {
            outgoing = outgoing_rx.next() => {
                if let Some(outgoing) = outgoing {
                    relay_input.write_all(outgoing.as_bytes()).await?;
                    relay_input.flush().await?;
                }
            }
            closed = connections.select_next_some() => {
                let (id, result): (u64, Result<()>) = closed;
                if let Err(error) = result {
                    log::error!("MCP connection over the relay failed: {error:#}");
                }
                senders.remove(&id);
                outgoing_tx.unbounded_send(format!("{id}\n"))?;
            }
            line = lines.next() => {
                let Some(line) = line else { return Ok(()) };
                let line = line?;
                let (id, message) = match line.split_once(' ') {
                    Some((id, message)) => (id, Some(message)),
                    None => (line.as_str(), None),
                };
                // Shell startup files can print lines of their own.
                let Ok(id) = id.parse::<u64>() else { continue };
                let Some(message) = message else {
                    senders.remove(&id);
                    continue;
                };
                let sender = senders.entry(id).or_insert_with(|| {
                    let (sender, incoming) = unbounded();
                    let outgoing_tx = outgoing_tx.clone();
                    connections.push(
                        async move { (id, serve(id, socket, incoming, outgoing_tx).await) }.boxed(),
                    );
                    sender
                });
                // A connection that just ended is cleaned up on the next pass.
                sender.unbounded_send(format!("{message}\n")).ok();
            }
        }
    }
}

async fn serve(
    id: u64,
    socket: &Path,
    mut incoming: UnboundedReceiver<String>,
    outgoing: UnboundedSender<String>,
) -> Result<()> {
    let (reader, mut writer) = UnixStream::connect(socket).await?.split();
    let mut lines = BufReader::new(reader).lines().fuse();
    loop {
        select_biased! {
            message = incoming.next().fuse() => {
                let Some(message) = message else { return Ok(()) };
                writer.write_all(message.as_bytes()).await?;
            }
            line = lines.next() => {
                let Some(line) = line else { return Ok(()) };
                outgoing.unbounded_send(format!("{id} {}\n", line?))?;
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use net::async_net::UnixListener;

    #[test]
    fn test_forwards_each_connection_to_the_socket() -> Result<()> {
        smol::block_on(async {
            let directory = tempfile::tempdir()?;
            let socket = directory.path().join("mcp.sock");
            let listener = UnixListener::bind(&socket)?;
            let (mut relay, zed) = UnixStream::pair()?;
            let (zed_reader, zed_writer) = zed.split();
            let running =
                smol::spawn(async move { forward(zed_reader, zed_writer, &socket).await });

            relay.write_all(b"welcome to bash\n3 hello there\n").await?;
            let (mut third, _) = listener.accept().await?;
            let mut line = String::new();
            BufReader::new(third.clone()).read_line(&mut line).await?;
            assert_eq!(line, "hello there\n");

            relay.write_all(b"4 again\n").await?;
            let (mut fourth, _) = listener.accept().await?;
            fourth.write_all(b"from fourth\n").await?;
            let mut from_zed = BufReader::new(relay.clone()).lines();
            assert_eq!(
                from_zed.next().await.transpose()?,
                Some("4 from fourth".into())
            );
            third.write_all(b"from third\n").await?;
            assert_eq!(
                from_zed.next().await.transpose()?,
                Some("3 from third".into())
            );

            // The relay closing a connection closes Zed's end, and the other way around.
            relay.write_all(b"3\n").await?;
            assert_eq!(third.read(&mut [0; 8]).await?, 0);
            assert_eq!(from_zed.next().await.transpose()?, Some("3".into()));
            drop(fourth);
            assert_eq!(from_zed.next().await.transpose()?, Some("4".into()));

            relay.shutdown(std::net::Shutdown::Write)?;
            running.await
        })
    }
}

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex, PoisonError};

type Connections = Arc<Mutex<HashMap<u64, UnixStream>>>;

/// Zzed: listens on `socket` for `zzed_mcp_bridge` connections and carries them all over
/// this process's stdin and stdout, for remote hosts that can't forward a socket back to
/// Zed (WSL). Each line is a connection's number, a space and one line of its traffic; the
/// number alone means that side closed the connection. Zed's end is
/// `context_server::zzed_stdio_forward`.
pub fn zzed_mcp_relay(socket: &str) -> io::Result<()> {
    if let Err(error) = std::fs::remove_file(socket)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    let listener = UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    relay(listener, io::stdin().lock(), io::stdout())
}

/// Runs until `input` ends, which is when Zed goes away.
fn relay(
    listener: UnixListener,
    input: impl BufRead,
    output: impl Write + Send + 'static,
) -> io::Result<()> {
    let connections = Connections::default();
    let output = Arc::new(Mutex::new(output));
    std::thread::spawn({
        let connections = connections.clone();
        move || {
            for (id, stream) in (0..).zip(listener.incoming()) {
                let accepted = stream.and_then(|stream| Ok((stream.try_clone()?, stream)));
                let (writer, reader) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        eprintln!("Error accepting an MCP connection: {error}");
                        continue;
                    }
                };
                lock(&connections).insert(id, writer);
                let connections = connections.clone();
                let output = output.clone();
                std::thread::spawn(move || {
                    for line in BufReader::new(reader).lines() {
                        let Ok(line) = line else { break };
                        if write_line(&output, &format!("{id} {line}\n")).is_err() {
                            break;
                        }
                    }
                    lock(&connections).remove(&id);
                    if let Err(error) = write_line(&output, &format!("{id}\n")) {
                        eprintln!("Error closing an MCP connection: {error}");
                    }
                });
            }
        }
    });
    for line in input.lines() {
        let line = line?;
        let (id, message) = match line.split_once(' ') {
            Some((id, message)) => (id, Some(message)),
            None => (line.as_str(), None),
        };
        let Ok(id) = id.parse::<u64>() else { continue };
        // Writing outside the lock keeps one stuck agent from blocking new connections.
        let stream = match lock(&connections).get(&id).map(UnixStream::try_clone) {
            Some(stream) => stream?,
            None => continue,
        };
        let is_open = message.is_some_and(|message| {
            (&stream)
                .write_all(format!("{message}\n").as_bytes())
                .is_ok()
        });
        if !is_open {
            lock(&connections).remove(&id);
            if let Err(error) = stream.shutdown(Shutdown::Both) {
                eprintln!("Error closing an MCP connection: {error}");
            }
        }
    }
    Ok(())
}

fn write_line(output: &Mutex<impl Write>, line: &str) -> io::Result<()> {
    let mut output = lock(output);
    output.write_all(line.as_bytes())?;
    output.flush()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_connections_share_one_stream() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let socket = directory.path().join("mcp.sock");
        let listener = UnixListener::bind(&socket)?;
        let (zed, relay_end) = UnixStream::pair()?;
        let relay_input = BufReader::new(relay_end.try_clone()?);
        let running = std::thread::spawn(move || relay(listener, relay_input, relay_end));
        let mut from_relay = BufReader::new(zed.try_clone()?).lines();
        let mut next = || from_relay.next().expect("a line");

        let mut first = UnixStream::connect(&socket)?;
        first.write_all(b"{\"a\":1}\n")?;
        assert_eq!(next()?, "0 {\"a\":1}");
        let mut second = UnixStream::connect(&socket)?;
        second.write_all(b"two words\n")?;
        assert_eq!(next()?, "1 two words");

        (&zed).write_all(b"noise\n1 for second\n0 for first\n")?;
        let mut line = String::new();
        BufReader::new(first.try_clone()?).read_line(&mut line)?;
        assert_eq!(line, "for first\n");
        line.clear();
        let mut second_reader = BufReader::new(second.try_clone()?);
        second_reader.read_line(&mut line)?;
        assert_eq!(line, "for second\n");

        drop(first);
        assert_eq!(next()?, "0");
        (&zed).write_all(b"1\n")?;
        line.clear();
        assert_eq!(second_reader.read_line(&mut line)?, 0);
        assert_eq!(next()?, "1");

        zed.shutdown(Shutdown::Write)?;
        running.join().expect("relay thread")
    }
}

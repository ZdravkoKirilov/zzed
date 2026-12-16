/// Zzed: runs as the stdio MCP server that agents start for Zed's coordination
/// tools, relaying stdin and stdout to Zed's MCP socket. The first line names
/// the calling session, so Zed knows which thread a tool call comes from.
pub fn zzed_mcp_bridge(socket: &str, caller: &str) {
    use std::io::{self, Read as _, Write as _};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;
    use std::process::exit;
    use std::time::{Duration, Instant};

    // Over SSH the socket is a reverse forward that may still be starting.
    let deadline = Instant::now() + Duration::from_secs(10);
    let stream = loop {
        match UnixStream::connect(socket) {
            Ok(stream) => break stream,
            Err(error) if Instant::now() < deadline => {
                log::debug!("waiting for {socket}: {error}");
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                eprintln!("Error connecting to Zed's MCP socket {socket}: {error}");
                exit(1);
            }
        }
    };
    let handshake = format!(
        "{{\"jsonrpc\":\"2.0\",\"method\":\"zzed/caller\",\"params\":{{\"caller\":{}}}}}\n",
        json_string(caller)
    );
    let mut writer = match stream.try_clone() {
        Ok(writer) => writer,
        Err(error) => {
            eprintln!("Error cloning MCP socket: {error}");
            exit(1);
        }
    };
    if let Err(error) = writer.write_all(handshake.as_bytes()) {
        eprintln!("Error writing to Zed's MCP socket: {error}");
        exit(1);
    }
    std::thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buffer = [0; 8192];
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(length) => {
                    if writer.write_all(&buffer[..length]).is_err() {
                        break;
                    }
                }
            }
        }
        writer.shutdown(Shutdown::Write).ok();
    });
    let mut reader = stream;
    let mut stdout = io::stdout();
    let mut buffer = [0; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(length) => {
                if stdout.write_all(&buffer[..length]).is_err() || stdout.flush().is_err() {
                    break;
                }
            }
        }
    }
}

fn json_string(text: &str) -> String {
    let mut quoted = String::from("\"");
    for character in text.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            character if (character as u32) < 0x20 => {
                quoted.push_str(&format!("\\u{:04x}", character as u32))
            }
            character => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

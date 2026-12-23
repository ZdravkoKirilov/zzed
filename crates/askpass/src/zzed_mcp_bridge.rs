/// Zzed: runs as the stdio MCP server that agents start for Zed's coordination
/// tools, relaying stdin and stdout to Zed's MCP socket. The first line names
/// the calling session, so Zed knows which thread a tool call comes from.
pub fn zzed_mcp_bridge(socket: &str, caller: &str) {
    use net::UnixStream;
    use std::io::{self, Read as _, Write as _};
    use std::process::exit;
    use std::time::{Duration, Instant};

    let is_on = std::env::var_os(crate::PATTERN_JOURNAL_OFF_ENV).is_none();
    if let Err(error) = crate::update_pattern_skill(util::paths::home_dir().as_path(), is_on) {
        eprintln!("Error updating the pattern journal skill: {error}");
    }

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
    #[cfg(unix)]
    let (mut reader, mut writer) = match stream.try_clone() {
        Ok(writer) => (stream, writer),
        Err(error) => {
            eprintln!("Error cloning MCP socket: {error}");
            exit(1);
        }
    };
    #[cfg(windows)]
    let (mut reader, mut writer) = stream.into_split();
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
        #[cfg(unix)]
        writer.shutdown(std::net::Shutdown::Write).ok();
        // Windows sockets here can't be half closed; with its input gone, so is the agent.
        #[cfg(windows)]
        exit(0);
    });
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

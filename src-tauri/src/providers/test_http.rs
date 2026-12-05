use std::{
    io::{Read, Write},
    net::TcpListener,
    thread,
    time::Duration,
};

pub const TIMEOUT_TEST_CLIENT_LIMIT: Duration = Duration::from_millis(100);

const SILENT_SERVER_LIFETIME: Duration = Duration::from_secs(30);

/// Accepts one connection and never answers. The client timeout always
/// fires first; the server thread ends when the client drops the socket,
/// or after `SILENT_SERVER_LIFETIME` at the latest.
pub fn serve_silent() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("mock HTTP listener should bind");
    let address = listener
        .local_addr()
        .expect("mock listener should have an address");

    thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(SILENT_SERVER_LIFETIME));
        let mut buffer = [0_u8; 4096];
        // Read and discard until the peer closes (Ok(0)) or the lifetime ends.
        while matches!(stream.read(&mut buffer), Ok(read) if read > 0) {}
    });

    format!("http://{address}")
}

pub fn serve_once(status: u16, headers: &[(&str, &str)], body: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("mock HTTP listener should bind");
    let address = listener
        .local_addr()
        .expect("mock listener should have an address");
    let headers = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect::<String>();
    let body = body.to_owned();

    thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut request = [0_u8; 4096];
        let _ = stream.read(&mut request);
        let reason = match status {
            200 => "OK",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            429 => "Too Many Requests",
            _ => "Test Response",
        };
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
    });

    format!("http://{address}")
}

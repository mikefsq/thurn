//! Local token endpoints for tests here and in the crates above.
use std::io::{BufRead, BufReader, Read, Write};

pub fn endpoint(status: &'static str, body: &'static str) -> (String, std::thread::JoinHandle<(String, String)>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/oauth", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(&socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("POST /oauth ") || line.starts_with("POST /rotate "));
        let mut length = None;
        let mut content_type = String::new();
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" { break; }
            let (name, value) = line.split_once(':').unwrap();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = Some(value.trim().parse::<usize>().unwrap()),
                "content-type" => content_type = value.trim().to_owned(),
                _ => {}
            }
        }
        let mut request = vec![0; length.unwrap()];
        reader.read_exact(&mut request).unwrap();
        write!(socket, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        (content_type, String::from_utf8(request).unwrap())
    });
    (url, server)
}

/// Answer the next revocation on this thread.
pub fn revoke_at(status: &'static str, response: &'static str) -> std::thread::JoinHandle<(String, String)> {
    let (url, server) = endpoint(status, response);
    super::revoke::URL.with_borrow_mut(|u| *u = Some(url));
    server
}

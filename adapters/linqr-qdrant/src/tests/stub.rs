use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;

pub fn serve(statuses: &[u16]) -> (String, thread::JoinHandle<Vec<String>>) {
    serve_body(statuses, r#"{"result":{"points":[]}}"#)
}

pub fn serve_body(
    statuses: &[u16],
    body: &'static str,
) -> (String, thread::JoinHandle<Vec<String>>) {
    serve_with(statuses, move |_, _, _| body.to_owned())
}

pub fn serve_with(
    statuses: &[u16],
    mut reply: impl FnMut(&str, u16, &[u8]) -> String + Send + 'static,
) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    let statuses = statuses.to_vec();
    let server = thread::spawn(move || {
        let mut paths = vec![];
        for status in statuses {
            let (mut conn, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&conn);
            let mut lines = reader.by_ref().lines().map(Result::unwrap);
            paths.push(lines.next().unwrap());
            let mut len = 0;
            for header in lines.take_while(|s| !s.is_empty()) {
                if let Some((_, size)) = header.to_lowercase().split_once("content-length:") {
                    len = size.trim().parse().unwrap();
                }
            }
            let mut request = vec![0; len];
            reader.read_exact(&mut request).unwrap();
            let body = reply(paths.last().unwrap(), status, &request);
            if status == 0 {
                continue;
            }
            write!(
                conn,
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        paths
    });
    (uri, server)
}

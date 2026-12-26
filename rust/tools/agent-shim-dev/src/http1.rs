//! A small HTTP/1.1 server for the plain-text loopback stand-ins: the mock provider, the OAuth MCP server and the measurement's fake upstream. One thread per connection, keep-alive, and request bodies framed by length or chunked.
//!
//! It exists beside `agent-shim-net`'s server because the OAuth rig has to see a connection's first bytes before anything parses them.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;

use serde_json::Value;

use crate::js;

/// The largest request head read, so a peer that never ends one cannot grow the buffer for ever.
const MAX_HEAD_BYTES: usize = 64 * 1024;

#[derive(Debug, Default)]
pub struct Request {
    pub method: String,
    /// The request target as sent: path and query.
    pub target: String,
    /// Header names lower-cased, in wire order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(held, _)| held == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    pub fn query(&self) -> &str {
        self.target.split_once('?').map_or("", |(_, query)| query)
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub const fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn json(status: u16, body: &Value) -> Self {
        Self {
            status,
            headers: vec![("content-type", "application/json".to_owned())],
            body: js::stringify(body).into_bytes(),
        }
    }
}

/// Something a server saw of a connection, for a rig that logs it.
pub enum Event<'a> {
    /// The first bytes a connection sent, before anything reads them as HTTP.
    FirstBytes(&'a [u8]),
    /// A request that could not be read.
    ClientError(&'a str),
}

pub type Handler = Arc<dyn Fn(&Request) -> Response + Send + Sync>;
pub type Observer = Arc<dyn Fn(Event<'_>) + Send + Sync>;

/// A listener on the loopback address: on `port`, or any free one for 0.
pub fn listen(port: u16) -> io::Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
}

/// Serves `listener` until the process ends.
pub fn serve(listener: &TcpListener, handler: &Handler, observer: Option<&Observer>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            continue;
        };
        let handler = Arc::clone(handler);
        let observer = observer.cloned();
        std::thread::spawn(move || connection(stream, &handler, observer.as_ref()));
    }
}

struct Connection {
    stream: TcpStream,
    buffer: Vec<u8>,
    observer: Option<Observer>,
    seen_bytes: bool,
}

impl Connection {
    /// Reads more of the connection into the buffer; false at its end.
    fn fill(&mut self) -> io::Result<bool> {
        let mut chunk = [0; 16 * 1024];
        let read = self.stream.read(&mut chunk)?;
        if read > 0 && !self.seen_bytes {
            self.seen_bytes = true;
            if let Some(observer) = &self.observer {
                observer(Event::FirstBytes(&chunk[..read]));
            }
        }
        self.buffer.extend_from_slice(&chunk[..read]);
        Ok(read > 0)
    }

    /// The buffered bytes up to and including `end`, reading until it arrives.
    fn until(&mut self, end: &[u8]) -> io::Result<Option<Vec<u8>>> {
        loop {
            if let Some(at) = self
                .buffer
                .windows(end.len())
                .position(|window| window == end)
            {
                return Ok(Some(self.buffer.drain(..at + end.len()).collect()));
            }
            if self.buffer.len() > MAX_HEAD_BYTES {
                return Err(invalid("a header section too large"));
            }
            if !self.fill()? {
                return if self.buffer.is_empty() {
                    Ok(None)
                } else {
                    Err(invalid("the connection ended inside a request"))
                };
            }
        }
    }

    fn exactly(&mut self, length: usize) -> io::Result<Vec<u8>> {
        while self.buffer.len() < length {
            if !self.fill()? {
                return Err(invalid("the connection ended inside a request body"));
            }
        }
        Ok(self.buffer.drain(..length).collect())
    }

    fn line(&mut self) -> io::Result<String> {
        let line = self
            .until(b"\r\n")?
            .ok_or_else(|| invalid("the connection ended inside a request body"))?;
        Ok(String::from_utf8_lossy(&line[..line.len() - 2]).into_owned())
    }

    fn chunked(&mut self) -> io::Result<Vec<u8>> {
        let mut body = Vec::new();
        loop {
            let line = self.line()?;
            let size = line.split(';').next().unwrap_or_default().trim();
            let size = usize::from_str_radix(size, 16).map_err(|_| invalid("a bad chunk size"))?;
            if size == 0 {
                while !self.line()?.is_empty() {}
                return Ok(body);
            }
            body.extend(self.exactly(size)?);
            self.exactly(2)?;
        }
    }

    /// The next request, or `None` when the connection ends between requests.
    fn request(&mut self) -> io::Result<Option<Request>> {
        let Some(head) = self.until(b"\r\n\r\n")? else {
            return Ok(None);
        };
        let head = String::from_utf8_lossy(&head);
        let mut lines = head.split("\r\n");
        let mut words = lines.next().unwrap_or_default().split(' ');
        let (Some(method), Some(target), Some(version)) =
            (words.next(), words.next(), words.next())
        else {
            return Err(invalid("a bad request line"));
        };
        if !version.starts_with("HTTP/1.") {
            return Err(invalid("not an HTTP/1 request"));
        }
        let mut request = Request {
            method: method.to_owned(),
            target: target.to_owned(),
            headers: lines
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.to_lowercase(), value.trim().to_owned()))
                .collect(),
            body: Vec::new(),
        };
        if request
            .header("expect")
            .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
        {
            self.stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        }
        if request
            .header("transfer-encoding")
            .is_some_and(|value| value.to_lowercase().contains("chunked"))
        {
            request.body = self.chunked()?;
        } else if let Some(length) = request.header("content-length") {
            let length = length
                .parse()
                .map_err(|_| invalid("a bad content length"))?;
            request.body = self.exactly(length)?;
        }
        Ok(Some(request))
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

const fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "",
    }
}

fn write_response(stream: &mut TcpStream, response: &Response, head: bool) -> io::Result<()> {
    let mut out = format!(
        "HTTP/1.1 {} {}\r\n",
        response.status,
        reason(response.status)
    );
    for (name, value) in &response.headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str(&format!("content-length: {}\r\n\r\n", response.body.len()));
    let mut out = out.into_bytes();
    if !head {
        out.extend_from_slice(&response.body);
    }
    stream.write_all(&out)
}

fn connection(stream: TcpStream, handler: &Handler, observer: Option<&Observer>) {
    let mut connection = Connection {
        stream,
        buffer: Vec::new(),
        observer: observer.cloned(),
        seen_bytes: false,
    };
    loop {
        let request = match connection.request() {
            Ok(Some(request)) => request,
            Ok(None) => return,
            Err(error) => {
                if let Some(observer) = observer {
                    observer(Event::ClientError(&error.to_string()));
                }
                return;
            }
        };
        let response = handler(&request);
        let close = request
            .header("connection")
            .is_some_and(|value| value.eq_ignore_ascii_case("close"));
        if write_response(&mut connection.stream, &response, request.method == "HEAD").is_err()
            || close
        {
            return;
        }
    }
}

#[cfg(test)]
pub mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    use super::*;

    /// Serves `handler` on a free loopback port from a thread of its own, and answers the port.
    pub fn spawn(handler: Handler, observer: Option<Observer>) -> u16 {
        let listener = listen(0).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || serve(&listener, &handler, observer.as_ref()));
        port
    }

    /// Sends `wire` and returns everything answered until the server closes.
    pub fn exchange(port: u16, wire: &str) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.write_all(wire.as_bytes()).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut answered = String::new();
        stream.read_to_string(&mut answered).unwrap();
        answered
    }

    #[test]
    fn keep_alive_requests_with_length_and_chunked_bodies_are_each_answered() {
        let port = spawn(
            Arc::new(|request: &Request| Response {
                status: 200,
                headers: Vec::new(),
                body: [request.path().as_bytes(), b" ", &request.body].concat(),
            }),
            None,
        );
        let answered = exchange(
            port,
            "POST /a?x=1 HTTP/1.1\r\nContent-Length: 2\r\n\r\nhiPOST /b HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nyes\r\n0\r\n\r\n",
        );
        assert_eq!(
            answered,
            "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\n/a hiHTTP/1.1 200 OK\r\ncontent-length: 6\r\n\r\n/b yes"
        );
    }
}

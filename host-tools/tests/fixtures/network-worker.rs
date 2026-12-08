//! Static fixture for the disposable shared-worker integration test.
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

fn main() -> std::io::Result<()> {
    assert_eq!(std::env::args().nth(1).as_deref(), Some("{}"));
    assert!(!Path::new("/workspace").exists());
    assert!(TcpStream::connect("127.0.0.1:38083").is_err());
    assert!("unlisted.test:48083".to_socket_addrs().is_err());
    assert!(TcpStream::connect("127.0.0.1:48083").is_err());
    let mut stream = TcpStream::connect("registry.test:48083")?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(b"GET /package HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n")?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.contains("gateway-payload"));
    println!("worker-only gateway passed");
    Ok(())
}

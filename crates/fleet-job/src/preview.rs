use std::io::{self, copy};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

/// Lightweight bidirectional TCP forwarder for sandbox preview ports
/// (ported from `job/src/job/preview.py`). Pure safe Rust, zero external proxy deps.
#[derive(Debug)]
pub struct PreviewForwarder {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl PreviewForwarder {
    pub fn start(target: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((inbound, _)) => {
                        let _ = inbound.set_nonblocking(false);
                        thread::spawn(move || {
                            let _ = proxy_connection(inbound, target);
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            local_addr,
            stop,
            handle: Some(handle),
        })
    }

    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

impl Drop for PreviewForwarder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn proxy_connection(mut inbound: TcpStream, target: SocketAddr) -> io::Result<()> {
    let mut outbound = TcpStream::connect_timeout(&target, Duration::from_secs(5))?;
    let mut in_clone = inbound.try_clone()?;
    let mut out_clone = outbound.try_clone()?;

    let t1 = thread::spawn(move || {
        let _ = copy(&mut inbound, &mut out_clone);
        let _ = out_clone.shutdown(std::net::Shutdown::Write);
    });
    let _ = copy(&mut outbound, &mut in_clone);
    let _ = in_clone.shutdown(std::net::Shutdown::Write);
    let _ = t1.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    #[test]
    fn preview_forwarder_proxies_real_loopback_tcp_traffic()
    -> Result<(), Box<dyn std::error::Error>> {
        // Real backend echo server on an ephemeral loopback port.
        let backend = TcpListener::bind("127.0.0.1:0")?;
        let backend_addr = backend.local_addr()?;
        let server = thread::spawn(move || {
            if let Ok((mut stream, _)) = backend.accept() {
                let mut buf = [0_u8; 64];
                if let Ok(n) = stream.read(&mut buf) {
                    let _ = stream.write_all(&buf[..n]);
                }
            }
        });

        let fwd = PreviewForwarder::start(backend_addr)?;
        let mut client = TcpStream::connect(fwd.local_addr())?;
        client.write_all(b"preview-ping")?;
        client.shutdown(std::net::Shutdown::Write)?;
        let mut reply = String::new();
        client.read_to_string(&mut reply)?;
        assert_eq!(reply, "preview-ping");
        let _ = server.join();
        Ok(())
    }
}

use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::time::Duration;

pub fn is_port_in_use(host: &str, port: u16) -> bool {
    TcpListener::bind((host, port)).is_err()
}

pub fn is_tunnel_listening(host: &str, port: u16, timeout: Duration) -> bool {
    let Ok(mut addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    addrs.any(|addr| TcpStream::connect_timeout(&addr, timeout).is_ok())
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::time::Duration;

    fn ephemeral_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn binds_ephemeral_port_then_reports_free() {
        let port = ephemeral_port();
        assert!(!super::is_port_in_use("127.0.0.1", port));
    }

    #[test]
    fn held_listener_reports_in_use() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(super::is_port_in_use("127.0.0.1", port));
    }

    #[test]
    fn connect_to_listener_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(super::is_tunnel_listening(
            "127.0.0.1",
            port,
            Duration::from_millis(500)
        ));
    }

    #[test]
    fn connect_to_closed_port_fails() {
        let port = ephemeral_port();
        assert!(!super::is_tunnel_listening(
            "127.0.0.1",
            port,
            Duration::from_millis(200)
        ));
    }
}

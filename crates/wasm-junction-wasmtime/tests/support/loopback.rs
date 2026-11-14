use std::io::{Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

/// How long a test waits for traffic to reach a peer before failing, rather than hanging.
const ARRIVAL_BOUND: Duration = Duration::from_secs(60);

/// A loopback peer the test guests' sockets reach.
///
/// Any process on the machine can reach its port, so it serves every connection or datagram,
/// answers only the guest's message, and stays open: stray traffic can neither take the guest's
/// place nor close the peer before the guest arrives.
pub(crate) struct LoopbackPeer {
    pub(crate) port: u16,
    protocol: &'static str,
    connected: Receiver<()>,
    heard: Receiver<()>,
}

impl LoopbackPeer {
    /// Starts a TCP peer that echoes the guest's `tcp` message.
    pub(crate) fn tcp_echo() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (connected, guest_connected) = mpsc::channel();
        let (heard, guest_heard) = mpsc::channel();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = connected.send(());
                let heard = heard.clone();
                thread::spawn(move || {
                    let mut bytes = [0; 3];
                    if stream.read_exact(&mut bytes).is_ok() && bytes == *b"tcp" {
                        let _ = heard.send(());
                        let _ = stream.write_all(&bytes);
                    }
                });
            }
        });
        Self {
            port,
            protocol: "TCP",
            connected: guest_connected,
            heard: guest_heard,
        }
    }

    /// Starts a UDP peer that echoes the guest's `udp` datagram.
    #[allow(dead_code, reason = "the socket policy test reaches only a TCP peer")]
    pub(crate) fn udp_echo() -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let (heard, guest_heard) = mpsc::channel();
        thread::spawn(move || {
            let mut bytes = [0; 64];
            while let Ok((length, peer)) = socket.recv_from(&mut bytes) {
                if bytes[..length] == *b"udp" {
                    let _ = heard.send(());
                    let _ = socket.send_to(&bytes[..length], peer);
                }
            }
        });
        Self {
            port,
            protocol: "UDP",
            connected: mpsc::channel().1,
            heard: guest_heard,
        }
    }

    /// Waits until a connection has reached this TCP peer, for a guest that connects but sends
    /// nothing. Stray connections count too, as they would for any listener.
    #[allow(dead_code, reason = "only the coverage test connects without sending")]
    pub(crate) fn wait_for_connection(&self) {
        self.wait(&self.connected, "no connection");
    }

    /// Waits until the guest's message has reached the peer.
    #[allow(
        dead_code,
        reason = "only some tests check delivery beyond the guest's answer"
    )]
    pub(crate) fn wait_for_guest(&self) {
        self.wait(&self.heard, "no guest message");
    }

    fn wait(&self, arrival: &Receiver<()>, missing: &str) {
        assert!(
            arrival.recv_timeout(ARRIVAL_BOUND).is_ok(),
            "the {} peer on port {} got {missing} within {ARRIVAL_BOUND:?}",
            self.protocol,
            self.port
        );
    }
}

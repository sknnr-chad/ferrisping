//! Checking whether a TCP port accepts connections: connect, note what came back,
//! and close, without sending any data.
//!
//! It's an ordinary connection, so it needs no administrator rights. Two things
//! differ from what Windows does by itself:
//!
//! - One attempt goes out per check. Windows would try a refused port again for two
//!   seconds before saying so, and by then the check has timed out: a port that
//!   refuses would look like a host that's gone.
//! - A connection that opened is closed with a reset. The usual close keeps the local
//!   port in use for a while afterwards, and checks of many hosts would use up the
//!   ports this computer has for connecting to anything else.

use std::net::SocketAddr;
use std::time::Duration;

use crate::history::Outcome;

/// Connect to `dest` and close the connection again. An open port is a reply, whose
/// round trip is the time it took to connect.
///
/// Blocks the calling thread for up to `timeout`; the engine runs it on a worker thread.
pub(crate) fn check(dest: SocketAddr, timeout: Duration) -> Outcome {
    windows_impl::check(dest, timeout)
}

#[cfg(windows)]
mod windows_impl {
    use std::mem::size_of;
    use std::net::SocketAddr;
    use std::ptr::{null, null_mut};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, FD_SET, FIONBIO, IN_ADDR, IN_ADDR_0, IN6_ADDR, IN6_ADDR_0, INVALID_SOCKET, IPPROTO_TCP,
        LINGER, SIO_TCP_INITIAL_RTO, SO_ERROR, SO_LINGER, SOCK_STREAM, SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_INET,
        SOCKET, SOCKET_ERROR, SOL_SOCKET, TCP_INITIAL_RTO_NO_SYN_RETRANSMISSIONS, TCP_INITIAL_RTO_PARAMETERS, TIMEVAL,
        WSA_ERROR, WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED, WSADATA, WSAECONNREFUSED, WSAEHOSTDOWN,
        WSAEHOSTUNREACH, WSAENETDOWN, WSAENETUNREACH, WSAETIMEDOUT, WSAEWOULDBLOCK, WSAGetLastError, WSAIoctl,
        WSASocketW, WSAStartup, closesocket, connect, getsockopt, ioctlsocket, select, setsockopt,
    };

    use crate::history::Outcome;
    use crate::icmp::EchoStatus;

    /// How much longer than the timeout Windows is told to wait for an answer, so that
    /// it's the timeout that ends a check.
    const WAIT_MARGIN_MS: u128 = 100;

    /// Closes the socket when dropped.
    struct Socket(SOCKET);

    impl Drop for Socket {
        fn drop(&mut self) {
            unsafe { closesocket(self.0) };
        }
    }

    pub fn check(dest: SocketAddr, timeout: Duration) -> Outcome {
        match connect_once(dest, timeout) {
            Ok(rtt_ms) => Outcome::Reply { rtt_ms },
            Err(code) => failure(code),
        }
    }

    pub(super) fn failure(code: WSA_ERROR) -> Outcome {
        match code {
            WSAECONNREFUSED => Outcome::Refused,
            WSAETIMEDOUT => Outcome::Lost(EchoStatus::TimedOut),
            WSAEHOSTUNREACH | WSAENETUNREACH | WSAEHOSTDOWN | WSAENETDOWN => Outcome::Lost(EchoStatus::Unreachable),
            other => Outcome::Lost(EchoStatus::Failed(other as u32)),
        }
    }

    /// The time it took to connect in milliseconds, or Windows' error code.
    fn connect_once(dest: SocketAddr, timeout: Duration) -> Result<f32, WSA_ERROR> {
        start_winsock()?;
        let (address, length, family) = socket_address(dest);
        unsafe {
            let socket = WSASocketW(
                i32::from(family),
                SOCK_STREAM,
                IPPROTO_TCP,
                null(),
                0,
                WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
            );
            if socket == INVALID_SOCKET {
                return Err(WSAGetLastError());
            }
            let socket = Socket(socket);
            one_attempt(&socket, timeout)?;
            reset_on_close(&socket)?;
            let mut nonblocking = 1u32;
            succeeded(ioctlsocket(socket.0, FIONBIO, &mut nonblocking))?;

            let started = Instant::now();
            if connect(socket.0, (&raw const address).cast(), length) == SOCKET_ERROR {
                let error = WSAGetLastError();
                if error != WSAEWOULDBLOCK {
                    return Err(error);
                }
                // A connection that opens makes the socket writable, and one that fails
                // is reported as an exception.
                let (mut opened, mut failed) = (only(&socket), only(&socket));
                let wait = TIMEVAL {
                    tv_sec: timeout.as_secs().min(i32::MAX as u64) as i32,
                    tv_usec: timeout.subsec_micros() as i32,
                };
                match select(0, null_mut(), &mut opened, &mut failed, &wait) {
                    SOCKET_ERROR => return Err(WSAGetLastError()),
                    0 => return Err(WSAETIMEDOUT),
                    _ => {}
                }
            }
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            let mut error = 0i32;
            let mut size = size_of::<i32>() as i32;
            let into = (&raw mut error).cast();
            succeeded(getsockopt(socket.0, SOL_SOCKET, SO_ERROR, into, &mut size))?;
            if error != 0 {
                return Err(error);
            }
            Ok(elapsed_ms as f32)
        }
    }

    /// Winsock has to be started once before it's used, and stays started.
    fn start_winsock() -> Result<(), WSA_ERROR> {
        static STARTED: OnceLock<WSA_ERROR> = OnceLock::new();
        let error = *STARTED.get_or_init(|| {
            let mut data = WSADATA::default();
            // Version 2.2.
            unsafe { WSAStartup(0x0202, &mut data) }
        });
        if error == 0 { Ok(()) } else { Err(error) }
    }

    /// Send a single attempt to connect, and wait for its answer until the timeout.
    /// By itself Windows gives a lone attempt one second. It takes up to three.
    unsafe fn one_attempt(socket: &Socket, timeout: Duration) -> Result<(), WSA_ERROR> {
        let wait_ms = (timeout.as_millis() + WAIT_MARGIN_MS).min(u128::from(u16::MAX - 2));
        let parameters = TCP_INITIAL_RTO_PARAMETERS {
            Rtt: wait_ms as u16,
            MaxSynRetransmissions: TCP_INITIAL_RTO_NO_SYN_RETRANSMISSIONS as u8,
        };
        let mut returned = 0u32;
        succeeded(unsafe {
            WSAIoctl(
                socket.0,
                SIO_TCP_INITIAL_RTO,
                (&raw const parameters).cast(),
                size_of::<TCP_INITIAL_RTO_PARAMETERS>() as u32,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
                None,
            )
        })
    }

    /// Close with a reset, which frees the local port at once.
    unsafe fn reset_on_close(socket: &Socket) -> Result<(), WSA_ERROR> {
        let linger = LINGER {
            l_onoff: 1,
            l_linger: 0,
        };
        let size = size_of::<LINGER>() as i32;
        succeeded(unsafe { setsockopt(socket.0, SOL_SOCKET, SO_LINGER, (&raw const linger).cast(), size) })
    }

    fn succeeded(result: i32) -> Result<(), WSA_ERROR> {
        if result == SOCKET_ERROR {
            Err(unsafe { WSAGetLastError() })
        } else {
            Ok(())
        }
    }

    /// A set of one socket, for `select`.
    fn only(socket: &Socket) -> FD_SET {
        let mut set = FD_SET {
            fd_count: 1,
            ..Default::default()
        };
        set.fd_array[0] = socket.0;
        set
    }

    /// `dest` as Winsock takes it, with its size and address family.
    fn socket_address(dest: SocketAddr) -> (SOCKADDR_INET, i32, u16) {
        match dest {
            SocketAddr::V4(dest) => {
                let address = SOCKADDR_IN {
                    sin_family: AF_INET,
                    sin_port: dest.port().to_be(),
                    sin_addr: IN_ADDR {
                        S_un: IN_ADDR_0 {
                            S_addr: u32::from_ne_bytes(dest.ip().octets()),
                        },
                    },
                    ..Default::default()
                };
                (
                    SOCKADDR_INET { Ipv4: address },
                    size_of::<SOCKADDR_IN>() as i32,
                    AF_INET,
                )
            }
            SocketAddr::V6(dest) => {
                let address = SOCKADDR_IN6 {
                    sin6_family: AF_INET6,
                    sin6_port: dest.port().to_be(),
                    sin6_addr: IN6_ADDR {
                        u: IN6_ADDR_0 {
                            Byte: dest.ip().octets(),
                        },
                    },
                    ..Default::default()
                };
                (
                    SOCKADDR_INET { Ipv6: address },
                    size_of::<SOCKADDR_IN6>() as i32,
                    AF_INET6,
                )
            }
        }
    }
}

#[cfg(not(windows))]
mod windows_impl {
    //! Placeholder so the crate builds elsewhere; probing is Windows-only for now.
    use std::net::SocketAddr;
    use std::time::Duration;

    use crate::history::Outcome;
    use crate::icmp::EchoStatus;

    pub fn check(_: SocketAddr, _: Duration) -> Outcome {
        Outcome::Lost(EchoStatus::Failed(u32::MAX))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::io::Read;
    use std::net::TcpListener;
    use std::time::Instant;

    use super::*;
    use crate::icmp::EchoStatus;

    const TIMEOUT: Duration = Duration::from_secs(2);

    /// A loopback port that nothing listens on.
    fn closed_port(address: &str) -> SocketAddr {
        let listener = TcpListener::bind((address, 0)).expect("a free port");
        listener.local_addr().expect("its address")
    }

    #[test]
    fn an_open_port_answers_and_gets_no_data() {
        for address in ["127.0.0.1", "::1"] {
            let listener = TcpListener::bind((address, 0)).expect("a free port");
            let dest = listener.local_addr().expect("its address");
            let Outcome::Reply { rtt_ms } = check(dest, TIMEOUT) else {
                panic!("{dest} is open");
            };
            assert!((0.0..1000.0).contains(&rtt_ms), "{rtt_ms} ms");
            let (mut connection, _) = listener.accept().expect("the check's connection");
            let mut received = Vec::new();
            // Closed with a reset, which reads as an error rather than as the end.
            let _ = connection.read_to_end(&mut received);
            assert!(received.is_empty(), "a check sends no data");
        }
    }

    #[test]
    fn a_closed_port_refuses_well_within_the_timeout() {
        for address in ["127.0.0.1", "::1"] {
            let dest = closed_port(address);
            let started = Instant::now();
            assert_eq!(check(dest, TIMEOUT), Outcome::Refused, "{dest}");
            // Windows by itself tries again for two seconds first.
            assert!(started.elapsed() < TIMEOUT / 2, "{:?}", started.elapsed());
        }
    }

    #[test]
    fn what_windows_says_becomes_an_outcome() {
        let lost = |code| windows_impl::failure(code);
        assert_eq!(lost(10061), Outcome::Refused);
        assert_eq!(lost(10060), Outcome::Lost(EchoStatus::TimedOut));
        assert_eq!(lost(10065), Outcome::Lost(EchoStatus::Unreachable));
        assert_eq!(lost(10051), Outcome::Lost(EchoStatus::Unreachable));
        assert_eq!(lost(10013), Outcome::Lost(EchoStatus::Failed(10013)));
    }
}

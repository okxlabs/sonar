//! Synchronous TPU transport. QUIC stream acknowledgments are not transaction confirmations.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use quinn_proto::crypto::rustls::QuicClientConfig;
use quinn_proto::{
    ClientConfig, Connection, ConnectionHandle, DatagramEvent, Dir, Endpoint, EndpointConfig,
    Event, StreamEvent, StreamId, WriteError,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, Error, SignatureScheme};
use solana_pubkey::Pubkey;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const ALPN: &[u8] = b"solana-tpu";
// RFC 8410 Ed25519 SubjectPublicKeyInfo DER, before the 32-byte public key.
const ED25519_SPKI_PREFIX: &[u8] = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";

#[derive(Debug)]
struct LeaderCertificate {
    identity: Pubkey,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for LeaderCertificate {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _chain: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, Error> {
        // TPU certificates are self-signed. Authenticate the key advertised by the leader.
        let spki = rustls::server::ParsedCertificate::try_from(cert)?.subject_public_key_info();
        if spki.as_ref().strip_prefix(ED25519_SPKI_PREFIX) != Some(self.identity.as_ref()) {
            return Err(CertificateError::ApplicationVerificationFailure.into());
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TPU requires TLS 1.3".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn client_config(identity: Pubkey) -> Result<ClientConfig> {
    // A fresh QUIC identity, separate from the wallet and buffer authority.
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_owned()])?.self_signed(&key)?;
    let provider = rustls::crypto::ring::default_provider();
    let verifier =
        LeaderCertificate { identity, algorithms: provider.signature_verification_algorithms };
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    Ok(ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?)))
}

struct Driver {
    socket: UdpSocket,
    endpoint: Endpoint,
    connection: Connection,
    handle: ConnectionHandle,
    output: Vec<u8>,
    input: Vec<u8>,
}

impl Driver {
    fn connect(identity: Pubkey, peer: SocketAddr) -> Result<Self> {
        let socket = UdpSocket::bind(if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" })?;
        let mut endpoint = Endpoint::new(Arc::new(EndpointConfig::default()), None, true, None);
        let mut driver = {
            let name = format!("{}.{}.sol", peer.ip().to_string().replace(':', "-"), peer.port());
            let (handle, connection) =
                endpoint.connect(Instant::now(), client_config(identity)?, peer, &name)?;
            Self::new(socket, endpoint, handle, connection)
        };
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            while let Some(event) = driver.connection.poll() {
                match event {
                    Event::Connected => return Ok(driver),
                    Event::ConnectionLost { reason } => return Err(reason.into()),
                    _ => {}
                }
            }
            driver.step(deadline)?;
        }
    }

    fn new(
        socket: UdpSocket,
        endpoint: Endpoint,
        handle: ConnectionHandle,
        connection: Connection,
    ) -> Self {
        Self { socket, endpoint, connection, handle, output: Vec::new(), input: vec![0; 65536] }
    }

    fn flush(&mut self, now: Instant) -> Result<()> {
        while let Some(event) = self.connection.poll_endpoint_events() {
            if let Some(event) = self.endpoint.handle_event(self.handle, event) {
                self.connection.handle_event(event);
            }
        }
        self.output.clear();
        // One UDP datagram at a time, without segmentation offload or async I/O.
        while let Some(tx) = self.connection.poll_transmit(now, 1, &mut self.output) {
            self.socket.send_to(&self.output[..tx.size], tx.destination).context("TPU UDP send")?;
            self.output.clear();
        }
        Ok(())
    }

    fn step(&mut self, deadline: Instant) -> Result<()> {
        let now = Instant::now();
        if now >= deadline {
            bail!("TPU QUIC timed out");
        }
        if self.connection.poll_timeout().is_some_and(|timer| timer <= now) {
            self.connection.handle_timeout(now);
        }
        self.flush(now)?;
        let wake = self.connection.poll_timeout().map_or(deadline, |timer| timer.min(deadline));
        self.socket.set_read_timeout(Some(
            wake.saturating_duration_since(Instant::now()).max(Duration::from_millis(1)),
        ))?;
        match self.socket.recv_from(&mut self.input) {
            Ok((len, from)) => match self.endpoint.handle(
                Instant::now(),
                from,
                None,
                None,
                bytes::BytesMut::from(&self.input[..len]),
                &mut self.output,
            ) {
                Some(DatagramEvent::ConnectionEvent(handle, event)) if handle == self.handle => {
                    self.connection.handle_event(event)
                }
                Some(DatagramEvent::Response(tx)) => {
                    self.socket.send_to(&self.output[..tx.size], tx.destination)?;
                }
                _ => {}
            },
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e).context("TPU UDP receive"),
        }
        Ok(())
    }

    fn send(
        &mut self,
        wires: &[&[u8]],
        acknowledged: &mut [bool],
        mut on_ack: impl FnMut(usize),
    ) -> Result<()> {
        let deadline = Instant::now() + SEND_TIMEOUT;
        let mut active: HashMap<StreamId, (usize, usize)> = HashMap::new();
        let (mut next, mut completed) = (0, 0);
        while completed < wires.len() {
            while let Some(event) = self.connection.poll() {
                match event {
                    Event::Stream(StreamEvent::Finished { id }) => {
                        if let Some((index, _)) = active.remove(&id) {
                            acknowledged[index] = true;
                            completed += 1;
                            on_ack(completed);
                        }
                    }
                    Event::Stream(StreamEvent::Stopped { error_code, .. }) => {
                        bail!("TPU stopped a write stream: {error_code}")
                    }
                    Event::ConnectionLost { reason } => return Err(reason.into()),
                    _ => {}
                }
            }
            if completed == wires.len() {
                break;
            }
            while next < wires.len() {
                let Some(id) = self.connection.streams().open(Dir::Uni) else { break };
                active.insert(id, (next, 0));
                next += 1;
            }
            for (&id, (index, offset)) in &mut active {
                let wire = wires[*index];
                if *offset == wire.len() {
                    continue;
                }
                let mut stream = self.connection.send_stream(id);
                match stream.write(&wire[*offset..]) {
                    Ok(written) => *offset += written,
                    Err(WriteError::Blocked) => continue,
                    Err(e) => return Err(e).context("TPU stream write"),
                }
                if *offset == wire.len() {
                    stream.finish().context("Finish TPU write stream")?;
                }
            }
            self.step(deadline)?;
        }
        Ok(())
    }
}

pub(crate) fn send_to_leader(
    leaders: &[(Pubkey, SocketAddr)],
    wires: &[&[u8]],
    acknowledged: &mut [bool],
    on_ack: impl FnMut(usize),
) -> Result<()> {
    let mut last_error = anyhow!("No leader advertised a TPU QUIC address");
    for &(identity, peer) in leaders {
        match Driver::connect(identity, peer) {
            Ok(mut driver) => {
                let result = driver.send(wires, acknowledged, on_ack);
                let now = Instant::now();
                driver.connection.close(now, 0u32.into(), bytes::Bytes::new());
                let _ = driver.flush(now);
                return result;
            }
            Err(error) => last_error = error.context(format!("Connect to leader TPU {peer}")),
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use quinn_proto::crypto::rustls::QuicServerConfig;
    use quinn_proto::{ReadError, ServerConfig, TransportConfig};

    use super::*;

    #[test]
    fn sends_full_size_v1_payloads_over_local_udp() -> Result<()> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
        let identity = Pubkey::new_from_array(key.public_key_raw().try_into()?);
        let cert = rcgen::CertificateParams::new(vec!["localhost".into()])?.self_signed(&key)?;
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut server = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        let mut transport = TransportConfig::default();
        transport.stream_receive_window(4096u32.into());
        transport.max_concurrent_uni_streams(1u32.into());
        server.transport_config(Arc::new(transport));
        let socket = UdpSocket::bind("127.0.0.1:0")?;
        let addr = socket.local_addr()?;
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        let receiver = std::thread::spawn(move || -> Result<Vec<Vec<u8>>> {
            let mut endpoint = Endpoint::new(
                Arc::new(EndpointConfig::default()),
                Some(Arc::new(server)),
                true,
                None,
            );
            let mut input = [0; 2048];
            let mut output = Vec::new();
            let (handle, conn) = loop {
                let (len, peer) = socket.recv_from(&mut input)?;
                let now = Instant::now();
                if let Some(DatagramEvent::NewConnection(incoming)) = endpoint.handle(
                    now,
                    peer,
                    None,
                    None,
                    bytes::BytesMut::from(&input[..len]),
                    &mut output,
                ) {
                    break endpoint
                        .accept(incoming, now, &mut output, None)
                        .map_err(|e| e.cause)?;
                }
            };
            let mut driver = Driver::new(socket, endpoint, handle, conn);
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut received = Vec::new();
            let mut current = None;
            while received.len() < 2 {
                while driver.connection.poll().is_some() {}
                if current.is_none() {
                    current =
                        driver.connection.streams().accept(Dir::Uni).map(|id| (id, Vec::new()));
                }
                if let Some((id, data)) = &mut current {
                    let mut stream = driver.connection.recv_stream(*id);
                    let mut chunks = stream.read(true)?;
                    let finished = loop {
                        match chunks.next(4096) {
                            Ok(Some(chunk)) => data.extend_from_slice(&chunk.bytes),
                            Ok(None) => break true,
                            Err(ReadError::Blocked) => break false,
                            Err(e) => return Err(e.into()),
                        }
                    };
                    let _ = chunks.finalize();
                    if finished {
                        received.push(current.take().unwrap().1);
                    }
                }
                if received.len() < 2 {
                    driver.step(deadline)?;
                }
            }
            driver.flush(Instant::now())?;
            Ok(received)
        });
        let first = vec![0x81; 3924];
        let second = vec![0x81; 4096];
        let mut acknowledged = [false; 2];
        send_to_leader(&[(identity, addr)], &[&first, &second], &mut acknowledged, |_| {})?;
        assert_eq!(acknowledged, [true, true]);
        assert_eq!(receiver.join().unwrap()?, [first, second]);
        Ok(())
    }
}

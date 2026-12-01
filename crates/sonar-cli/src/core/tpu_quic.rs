//! Synchronous TPU transport. QUIC stream acknowledgments are not transaction confirmations.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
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
use rustls::{DigitallySignedStruct, Error, SignatureScheme};

use crate::core::rpc_client::RpcClient;

const ALPN: &[u8] = b"solana-tpu";
const LEADER_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_BATCH_SIZE: usize = 32;
const MAX_READ_WAIT: Duration = Duration::from_millis(50);

#[derive(Debug)]
struct TpuCertificateVerifier {
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for TpuCertificateVerifier {
    fn verify_server_cert(
        &self,
        _cert: &CertificateDer<'_>,
        _chain: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, Error> {
        // Like Agave, accept the self-signed TPU certificate. The TLS signature
        // check still requires proof of possession of the certificate key.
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

fn client_config() -> Result<ClientConfig> {
    // One ephemeral QUIC identity per upload, separate from the wallet and buffer authority.
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_owned()])?.self_signed(&key)?;
    let provider = rustls::crypto::ring::default_provider();
    let verifier =
        TpuCertificateVerifier { algorithms: provider.signature_verification_algorithms };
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
    fn connect(
        config: ClientConfig,
        peer: SocketAddr,
        deadline: Instant,
        delivered: &AtomicBool,
    ) -> Result<Self> {
        let socket = UdpSocket::bind(if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" })?;
        let mut endpoint = Endpoint::new(Arc::new(EndpointConfig::default()), None, true, None);
        let mut driver = {
            let name = format!("{}.{}.sol", peer.ip().to_string().replace(':', "-"), peer.port());
            let (handle, connection) = endpoint.connect(Instant::now(), config, peer, &name)?;
            Self::new(socket, endpoint, handle, connection)
        };
        loop {
            while let Some(event) = driver.connection.poll() {
                match event {
                    Event::Connected => return Ok(driver),
                    Event::ConnectionLost { reason } => return Err(reason.into()),
                    _ => {}
                }
            }
            if delivered.load(Ordering::Relaxed) {
                bail!("Another TPU acknowledged the batch");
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
            wake.saturating_duration_since(Instant::now())
                .clamp(Duration::from_millis(1), MAX_READ_WAIT),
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
        deadline: Instant,
        delivered: &AtomicBool,
    ) -> Result<()> {
        let mut active: HashMap<StreamId, (usize, usize)> = HashMap::new();
        let (mut next, mut completed) = (0, 0);
        while completed < wires.len() {
            while let Some(event) = self.connection.poll() {
                match event {
                    Event::Stream(StreamEvent::Finished { id }) => {
                        if let Some((index, _)) = active.remove(&id) {
                            acknowledged[index] = true;
                            completed += 1;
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
            if delivered.load(Ordering::Relaxed) {
                bail!("Another TPU acknowledged the batch");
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

impl Drop for Driver {
    fn drop(&mut self) {
        let now = Instant::now();
        self.connection.close(now, 0u32.into(), bytes::Bytes::new());
        let _ = self.flush(now);
    }
}

pub(crate) struct TpuQuic {
    config: ClientConfig,
    leaders: HashMap<SocketAddr, Option<Driver>>,
    refreshed_at: Option<Instant>,
}

impl TpuQuic {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self { config: client_config()?, leaders: HashMap::new(), refreshed_at: None })
    }

    /// Record which transactions received a QUIC stream acknowledgment from at least one TPU.
    /// Leave unacknowledged transactions for RPC even if some sends fail.
    pub(crate) fn send(
        &mut self,
        rpc: &RpcClient,
        wires: &[&[u8]],
        acknowledged: &mut [bool],
    ) -> Result<()> {
        for (batch, flags) in
            wires.chunks(WRITE_BATCH_SIZE).zip(acknowledged.chunks_mut(WRITE_BATCH_SIZE))
        {
            if self.refreshed_at.is_none_or(|at| at.elapsed() >= LEADER_REFRESH_INTERVAL) {
                self.update_leaders(
                    rpc.get_tpu_leaders().context("Discover leader TPU addresses")?,
                );
            }
            self.send_batch(batch, flags)?;
        }
        Ok(())
    }

    fn update_leaders(&mut self, leaders: Vec<SocketAddr>) {
        self.leaders.retain(|addr, _| leaders.contains(addr));
        for addr in leaders {
            self.leaders.entry(addr).or_insert(None);
        }
        self.refreshed_at = Some(Instant::now());
    }

    fn send_batch(&mut self, wires: &[&[u8]], acknowledged: &mut [bool]) -> Result<()> {
        if self.leaders.is_empty() {
            bail!("No leader advertised a TPU QUIC address");
        }

        let deadline = Instant::now() + SEND_TIMEOUT;
        let delivered = AtomicBool::new(false);
        let mut error = None;
        thread::scope(|scope| {
            let workers: Vec<_> = self
                .leaders
                .iter_mut()
                .map(|(&peer, connection)| {
                    let config = self.config.clone();
                    let delivered = &delivered;
                    scope.spawn(move || {
                        let mut flags = vec![false; wires.len()];
                        let result = send_to_peer(
                            connection, config, peer, deadline, delivered, wires, &mut flags,
                        );
                        (flags, result)
                    })
                })
                .collect();
            for worker in workers {
                let (flags, result) = worker.join().expect("TPU worker panicked");
                for (ack, flag) in acknowledged.iter_mut().zip(flags) {
                    *ack |= flag;
                }
                if let Err(failed) = result {
                    error = Some(failed);
                }
            }
        });
        if acknowledged.iter().any(|&ack| ack) {
            Ok(())
        } else {
            Err(error.unwrap_or_else(|| anyhow!("No leader acknowledged a TPU write")))
        }
    }
}

fn send_to_peer(
    connection: &mut Option<Driver>,
    config: ClientConfig,
    peer: SocketAddr,
    deadline: Instant,
    delivered: &AtomicBool,
    wires: &[&[u8]],
    acknowledged: &mut [bool],
) -> Result<()> {
    // Reuse the connection while this address is in the refreshed leader window.
    let mut driver = match connection.take() {
        Some(driver) => driver,
        None => {
            let driver = Driver::connect(config, peer, deadline, delivered)
                .with_context(|| format!("Connect to leader TPU {peer}"))?;
            log::debug!("Connected to leader TPU {peer}");
            driver
        }
    };
    driver
        .send(wires, acknowledged, deadline, delivered)
        .with_context(|| format!("Send to leader TPU {peer}"))?;
    *connection = Some(driver);
    // A silent TPU must not delay the next batch if another acknowledged all writes.
    delivered.store(true, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use quinn_proto::crypto::rustls::QuicServerConfig;
    use quinn_proto::{ReadError, ServerConfig, TransportConfig};

    use super::*;

    #[test]
    fn dials_leaders_in_parallel_and_reuses_the_working_connection() -> Result<()> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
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
        let silent = UdpSocket::bind("127.0.0.1:0")?;
        let silent_addr = silent.local_addr()?;
        silent.set_read_timeout(Some(Duration::from_secs(2)))?;
        let receiver = thread::spawn(move || -> Result<Vec<Vec<u8>>> {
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
                    // The working TPU only replies after the client also dials the silent TPU.
                    silent.recv_from(&mut input).context("Expected a parallel dial")?;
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
        let mut tpu = TpuQuic::new()?;
        let mut acknowledged = [false; 2];
        tpu.update_leaders(vec![addr, silent_addr]);
        tpu.send_batch(&[&first], &mut acknowledged[..1])?;
        tpu.update_leaders(vec![addr]);
        assert!(!tpu.leaders.contains_key(&silent_addr));
        tpu.send_batch(&[&second], &mut acknowledged[1..])?;
        assert_eq!(acknowledged, [true, true]);
        assert_eq!(receiver.join().unwrap()?, [first, second]);
        Ok(())
    }
}

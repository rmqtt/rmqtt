//! External security report (2026-12), issue 2 — a single silent connection
//! can stall a QUIC or PROXY-protocol listener, and a silent plain-TCP
//! connection is never reaped.
//!
//! Three facets, one per case:
//!
//! * `security_quic_silent_conn_does_not_block_listener` — `accept_quic()`
//!   waits for the peer (handshake + first bidirectional stream) INSIDE the
//!   accept loop. A client that completes the QUIC handshake but never opens
//!   a stream therefore parks the whole listener; a second, well-behaved
//!   client gets no CONNACK within the case's budget. Pre-fix: the second
//!   client times out — the case fails there. Post-fix: CONNACK arrives.
//! * `security_proxy_silent_conn_does_not_block_listener` — with
//!   `proxy_protocol = true`, the bounded peek for the PROXY header runs in
//!   the accept loop, so each silent TCP connection delays every new client
//!   by the whole `proxy_protocol_timeout` (default 5s) plus a retry sleep.
//!   The case measures the CONNACK latency of a normal client behind one
//!   held-open silent connection: it must be well under one timeout.
//! * `security_silent_conn_closed_within_handshake_timeout` — without PROXY
//!   protocol a silent connection must still be closed by the broker within
//!   `handshake_timeout` (fixture: 5s). Pre-fix `probe_version` reads the
//!   first packet without any timeout, so the connection is never closed —
//!   the case fails there.
//!
//! Fixture: `configs/security-proxy-protocol` (MQTT 1946) and
//! `configs/security-handshake-timeout` (MQTT 1947). The QUIC case generates
//! its own broker config and certificates at runtime (TCP probe 1944, QUIC
//! 1945). Run the whole issue alone with:
//!
//!     ./target/release/mqtt_harness --binary target/release/rmqttd.exe \
//!         --workspace . --suites security_audit -t security_quic_silent \
//!         -t security_proxy_silent -t security_silent_conn

use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use quinn::{Connection, Endpoint, RecvStream, SendStream};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};

use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::v311::MqttV311Client;
use crate::tests::functional::transport_tls::MqttOverTransport;

use super::security_report_common::{run, spawn_broker};

const SUITE: &str = "security_audit";
const QUIC_TCP_ADDR: &str = "127.0.0.1:1944";
const QUIC_ADDR: &str = "127.0.0.1:1945";
const PROXY_MQTT_ADDR: &str = "127.0.0.1:1946";
const TIMEOUT_MQTT_ADDR: &str = "127.0.0.1:1947";
const SERVER_NAME: &str = "localhost";

// ---------------------------------------------------------------------------
// QUIC broker (runtime-generated config + certificates, no client auth)
// ---------------------------------------------------------------------------

struct QuicCerts {
    ca_pem: String,
    server_pem: String,
    server_key_pem: String,
}

/// Mint a fresh CA and server certificate (localhost / 127.0.0.1 SANs) via
/// rcgen — no openssl on the runner, nothing shared with other fixtures.
fn mint_server_certs() -> anyhow::Result<QuicCerts> {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, SanType,
    };

    let ca_key = KeyPair::generate()?;
    let mut ca_params = CertificateParams::new(Vec::<String>::new())?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.distinguished_name.push(DnType::CommonName, "rmqtt-test-security-quic-root");
    let ca_cert = ca_params.self_signed(&ca_key)?;

    let server_key = KeyPair::generate()?;
    let mut server_params = CertificateParams::new(vec!["localhost".into(), "127.0.0.1".into()])?;
    server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    server_params.distinguished_name.push(DnType::CommonName, "rmqtt-test-security-quic-server");
    server_params.subject_alt_names = vec![
        SanType::DnsName("localhost".try_into()?),
        SanType::IpAddress(std::net::IpAddr::from([127, 0, 0, 1])),
    ];
    let server_cert = server_params.signed_by(&server_key, &ca_cert, &ca_key)?;

    Ok(QuicCerts {
        ca_pem: ca_cert.pem(),
        server_pem: server_cert.pem(),
        server_key_pem: server_key.serialize_pem(),
    })
}

/// Write the QUIC broker config into a private directory and spawn the node.
fn spawn_quic_broker(
    certs: &QuicCerts,
) -> anyhow::Result<crate::tests::functional::cluster_session_restart::ClusterNode> {
    use std::path::PathBuf;

    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("target").join("security-audit-quic");
    std::fs::create_dir_all(&dir)?;
    let plugins_dir = dir.join("plugins");
    std::fs::create_dir_all(&plugins_dir)?;
    std::fs::write(dir.join("ca.pem"), &certs.ca_pem)?;
    std::fs::write(dir.join("server.pem"), &certs.server_pem)?;
    std::fs::write(dir.join("server.key"), &certs.server_key_pem)?;
    let pem = |p: &std::path::Path| p.to_string_lossy().replace('\\', "/");

    // The TCP listener is the harness' readiness probe and nothing else; the
    // QUIC listener carries the traffic under test.
    let config_path = dir.join("rmqtt.toml");
    std::fs::write(
        &config_path,
        format!(
            "# Runtime-generated for the security-audit QUIC listener case.\n\
             node.id = 1\n\
             node.busy.check_enable = false\n\
             log.to = \"console\"\n\
             log.level = \"info\"\n\
             plugins.dir = \"{plugins_dir}\"\n\
             plugins.default_startups = []\n\
             plugins.disabled_default_startups = [\"rmqtt-acl\", \"rmqtt-counter\", \"rmqtt-http-api\"]\n\
             rpc.server_addr = \"127.0.0.1:5444\"\n\
             listener.tcp.internal.enable = false\n\
             listener.tcp.external.enable = true\n\
             listener.tcp.external.addr = \"{QUIC_TCP_ADDR}\"\n\
             listener.tcp.external.allow_anonymous = true\n\
             listener.ws.external.enable = false\n\
             listener.wss.external.enable = false\n\
             listener.tls.external.enable = false\n\
             listener.quic.external.enable = true\n\
             listener.quic.external.addr = \"{QUIC_ADDR}\"\n\
             listener.quic.external.allow_anonymous = true\n\
             listener.quic.external.cert = \"{server_pem}\"\n\
             listener.quic.external.key = \"{server_key}\"\n",
            plugins_dir = pem(&plugins_dir),
            server_pem = pem(&dir.join("server.pem")),
            server_key = pem(&dir.join("server.key")),
        ),
    )?;

    spawn_broker(config_path, QUIC_TCP_ADDR, "security-audit-quic-node.log")
}

// ---------------------------------------------------------------------------
// QUIC client (trusts the case's own CA; server auth only)
// ---------------------------------------------------------------------------

/// One bidirectional QUIC stream exposed as `AsyncRead + AsyncWrite`, so the
/// harness' MQTT client can drive it like the TLS/WS transports.
struct QuicBiStream {
    send: SendStream,
    recv: RecvStream,
}

impl AsyncRead for QuicBiStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        // Fully qualified: quinn has inherent `poll_*` helpers whose error
        // type would shadow the trait methods.
        AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buf)
    }
}

impl AsyncWrite for QuicBiStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}

impl Unpin for QuicBiStream {}

fn quic_client_config(ca_pem: &str) -> anyhow::Result<quinn::ClientConfig> {
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    use tokio_rustls::rustls::pki_types::CertificateDer;
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(ca_pem.as_bytes())?)?;
    let mut tls = ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    // The broker pins `alpn = ["mqtt", "mqttv5"]` on its QUIC endpoint.
    tls.alpn_protocols = vec![b"mqtt".to_vec()];

    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)?;
    let mut cfg = quinn::ClientConfig::new(std::sync::Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(quinn::IdleTimeout::try_from(Duration::from_secs(30))?));
    cfg.transport_config(std::sync::Arc::new(transport));
    Ok(cfg)
}

fn quic_endpoint(ca_pem: &str) -> anyhow::Result<Endpoint> {
    let mut endpoint = Endpoint::client(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    endpoint.set_default_client_config(quic_client_config(ca_pem)?);
    Ok(endpoint)
}

/// Complete the QUIC handshake and return WITHOUT opening any stream — the
/// shape of the connection that parks the pre-fix accept loop.
async fn connect_quic_handshake_only(ca_pem: &str) -> anyhow::Result<(Endpoint, Connection)> {
    let endpoint = quic_endpoint(ca_pem)?;
    let conn = endpoint.connect(SocketAddr::from(([127, 0, 0, 1], 1945)), SERVER_NAME)?.await?;
    Ok((endpoint, conn))
}

/// Complete the QUIC handshake, open a bidirectional stream and drive an
/// MQTT 3.1.1 CONNECT/CONNACK over it.
async fn connect_quic_mqtt(
    ca_pem: &str,
    client_id: &str,
) -> anyhow::Result<(Endpoint, Connection, MqttOverTransport<QuicBiStream>)> {
    let endpoint = quic_endpoint(ca_pem)?;
    let conn = endpoint.connect(SocketAddr::from(([127, 0, 0, 1], 1945)), SERVER_NAME)?.await?;
    let (send, recv) = conn.open_bi().await?;
    let stream = QuicBiStream { send, recv };
    let mqtt = MqttOverTransport::connect(stream, client_id).await?;
    Ok((endpoint, conn, mqtt))
}

// ---------------------------------------------------------------------------
// Cases
// ---------------------------------------------------------------------------

/// A QUIC connection that completes the handshake but never opens a stream
/// must not stop the listener from serving other clients.
pub struct SecurityQuicSilentConnDoesNotBlockListenerTest;

impl TestCase for SecurityQuicSilentConnDoesNotBlockListenerTest {
    fn name(&self) -> &str {
        "security_quic_silent_conn_does_not_block_listener"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let certs = mint_server_certs()?;
            let mut _node = spawn_quic_broker(&certs)?;
            let uid = uuid::Uuid::new_v4().simple().to_string();

            // The blocker: handshake only, no stream. Held open for the whole
            // case — the server must keep serving regardless.
            let (_blocker_endpoint, _blocker_conn) = connect_quic_handshake_only(&certs.ca_pem).await?;
            tokio::time::sleep(Duration::from_millis(500)).await;

            // A well-behaved client must still get its CONNACK promptly.
            let started = Instant::now();
            let (_, _, mut mqtt) = tokio::time::timeout(
                Duration::from_secs(10),
                connect_quic_mqtt(&certs.ca_pem, &format!("quic-ok-{uid}")),
            )
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "a silent QUIC connection (handshake without any stream) blocked the \
                     listener for {:?}; new clients got no CONNACK",
                    started.elapsed()
                )
            })??;
            let _ = mqtt.disconnect().await;
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(90)
    }
}

/// A silent TCP connection on a `proxy_protocol` listener must not delay a
/// normal client's CONNACK by the PROXY peek timeout.
pub struct SecurityProxySilentConnDoesNotBlockListenerTest;

impl TestCase for SecurityProxySilentConnDoesNotBlockListenerTest {
    fn name(&self) -> &str {
        "security_proxy_silent_conn_does_not_block_listener"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let config = crate::tests::fixture_config("security-proxy-protocol");
            let mut _node = spawn_broker(config, PROXY_MQTT_ADDR, "security-proxy-protocol-node.log")?;
            let uid = uuid::Uuid::new_v4().simple().to_string();

            // Positive control: the listener serves proxy-protocol clients.
            let control =
                tokio::time::timeout(Duration::from_secs(8), connect_proxy_raw(&format!("proxy-ok-{uid}")))
                    .await;
            control
                .map_err(|_| anyhow::anyhow!("control: proxy-protocol client got no CONNACK at all"))??;

            // The blocker: connected, sends nothing (no PROXY header).
            let silent = std::net::TcpStream::connect(PROXY_MQTT_ADDR)?;
            let _ = silent.set_read_timeout(Some(Duration::from_secs(10)));

            // A proxy-protocol client must still be served well within one
            // proxy_protocol_timeout (default 5s). Pre-fix the accept loop is
            // parked in the peek (~5s) plus the retry sleep (~1s).
            let started = Instant::now();
            let client = tokio::time::timeout(
                Duration::from_secs(10),
                connect_proxy_raw(&format!("proxy-real-{uid}")),
            )
            .await;
            let elapsed = started.elapsed();
            client.map_err(|_| {
                anyhow::anyhow!(
                    "proxy-protocol client got no CONNACK while a silent connection held the listener"
                )
            })??;
            drop(silent);

            if elapsed > Duration::from_secs(3) {
                anyhow::bail!(
                    "proxy client CONNACK took {elapsed:?} while a silent connection held \
                     the proxy_protocol listener; the PROXY-header peek must run per \
                     connection, not inside the accept loop"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// Send a PROXY protocol v1 header followed by a raw MQTT 3.1.1 CONNECT and
/// wait for the CONNACK. Returns the elapsed time (connect → CONNACK). A
/// plain-MQTT client cannot be used here: with `proxy_protocol = true` the
/// broker expects a PROXY header from every connection.
async fn connect_proxy_raw(client_id: &str) -> anyhow::Result<Duration> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let started = Instant::now();
    let mut stream = tokio::net::TcpStream::connect(PROXY_MQTT_ADDR).await?;

    // PROXY v1 header: source/destination only feed the session's remote_addr.
    let proxy_header = "PROXY TCP4 127.0.0.1 127.0.0.1 40000 1946\r\n".to_string();
    stream.write_all(proxy_header.as_bytes()).await?;

    // Raw MQTT 3.1.1 CONNECT (clean session, keep-alive 60, no credentials).
    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(&[0x00, 0x04]);
    body.extend_from_slice(b"MQTT");
    body.push(4); // protocol level 4 = MQTT 3.1.1
    body.push(0x02); // clean session
    body.extend_from_slice(&[0x00, 0x3C]); // keep alive 60
    let cid = client_id.as_bytes();
    body.extend_from_slice(&(cid.len() as u16).to_be_bytes());
    body.extend_from_slice(cid);
    let mut pkt = vec![0x10];
    let mut len = body.len();
    loop {
        let mut b = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            b |= 0x80;
        }
        pkt.push(b);
        if len == 0 {
            break;
        }
    }
    pkt.extend_from_slice(&body);
    stream.write_all(&pkt).await?;
    stream.flush().await?;

    // CONNACK: fixed header + remaining length + ack flags + return code.
    let mut ack = [0u8; 4];
    stream.read_exact(&mut ack).await?;
    if ack[0] != 0x20 || ack[3] != 0x00 {
        return Err(anyhow::anyhow!("expected a successful CONNACK, got {:02x?}", ack));
    }
    Ok(started.elapsed())
}

/// A plain TCP connection that never sends its first MQTT packet must be
/// closed by the broker within `handshake_timeout` (fixture: 5s).
pub struct SecuritySilentConnClosedWithinHandshakeTimeoutTest;

impl TestCase for SecuritySilentConnClosedWithinHandshakeTimeoutTest {
    fn name(&self) -> &str {
        "security_silent_conn_closed_within_handshake_timeout"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let config = crate::tests::fixture_config("security-handshake-timeout");
            let mut _node = spawn_broker(config, TIMEOUT_MQTT_ADDR, "security-handshake-timeout-node.log")?;
            let uid = uuid::Uuid::new_v4().simple().to_string();

            // Positive control: the listener is healthy.
            let control =
                MqttV311Client::connect(TIMEOUT_MQTT_ADDR, &format!("hs-ok-{uid}"), Duration::from_secs(8))
                    .await?;
            let _ = control.disconnect().await;

            // The probe: connected, sends nothing. handshake_timeout is 5s,
            // allow 12s (timeout + generous scheduling margin) for the close.
            let started = Instant::now();
            let mut silent = tokio::net::TcpStream::connect(TIMEOUT_MQTT_ADDR).await?;
            let mut buf = [0u8; 64];
            let read = tokio::time::timeout(Duration::from_secs(12), silent.read(&mut buf)).await;
            let elapsed = started.elapsed();

            match read {
                Ok(Ok(0)) => Ok(()), // closed by the broker: the expectation
                Ok(Ok(n)) => Err(anyhow::anyhow!(
                    "broker sent {n} unexpected bytes to the silent connection instead of closing it"
                )),
                Ok(Err(e)) => Err(anyhow::anyhow!("read on the silent connection failed: {e}")),
                Err(_) => Err(anyhow::anyhow!(
                    "broker did not close the silent connection within 12s (handshake_timeout \
                     is 5s); the first-packet probe has no timeout ({elapsed:?})"
                )),
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

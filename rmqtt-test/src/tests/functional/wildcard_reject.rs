//! Wildcard publish rejection tests

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;

/// Test that publishing to wildcard topics is handled (v3.1.1)
/// Per MQTT spec, clients MUST NOT publish to topics containing wildcards (# or +).
/// The broker may disconnect the client or silently reject such publishes.
pub struct PublishWildcardRejectTest;

impl TestCase for PublishWildcardRejectTest {
    fn name(&self) -> &str {
        "publish_wildcard_reject"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result: anyhow::Result<()> = rt.block_on(async {
            let mut subscriber = crate::mqtt::v311::MqttV311Client::connect(
                &ctx.config.broker_addr,
                "wildcard-reject-sub",
                ctx.config.connect_timeout,
            )
            .await?;

            // Subscribe to something to verify connectivity
            subscriber.subscribe("test/wildcard/monitor", QoS::AtLeastOnce).await?;
            tokio::time::sleep(Duration::from_millis(100)).await;

            let publisher = crate::mqtt::v311::MqttV311Client::connect(
                &ctx.config.broker_addr,
                "wildcard-reject-pub",
                ctx.config.connect_timeout,
            )
            .await?;

            // Try publishing to wildcard topics with QoS 1
            // The broker may close the connection instead of answering with a PUBACK,
            // and a publish on a closed connection never completes.
            let wait = Duration::from_secs(1);
            for topic in ["test/#", "test/+"] {
                let publish = publisher.publish(topic, b"wildcard", QoS::AtLeastOnce, false);
                let _ = tokio::time::timeout(wait, publish).await;
            }

            tokio::time::sleep(Duration::from_millis(200)).await;

            // Check if still connected after wildcard publishes
            // If the broker disconnects us, is_connected() will return false
            if publisher.is_connected() {
                // Broker didn't disconnect us - acceptable behavior
                publisher.disconnect().await?;
            }

            // Verify subscriber didn't receive the wildcard messages
            let msg = subscriber.recv_message_timeout(Duration::from_secs(2)).await;
            subscriber.disconnect().await?;

            if msg.is_some() {
                return Err(anyhow::anyhow!(
                    "subscriber unexpectedly received a message from wildcard publish"
                ));
            }

            Ok(())
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), "functional_v311", start.elapsed()),
            Err(e) => TestResult::failed(self.name(), "functional_v311", start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(10)
    }
}

/// An invalid Topic Name (`+`, `#`, U+0000) in a PUBLISH or in the Will of a
/// CONNECT is refused. Raw sockets, so that the broker's answer is visible.
pub struct TopicNameRejectTest;

fn packet(kind: u8, body: Vec<u8>) -> Vec<u8> {
    let mut out = vec![kind, body.len() as u8];
    out.extend(body);
    out
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend((s.len() as u16).to_be_bytes());
    out.extend(s.as_bytes());
}

/// `level` is the protocol level: 4 for MQTT 3.1.1, 5 for MQTT 5.0.
fn raw_connect(addr: &str, level: u8, will: Option<&str>) -> anyhow::Result<(TcpStream, [u8; 4])> {
    let mut body = Vec::new();
    put_str(&mut body, "MQTT");
    body.extend([level, if will.is_some() { 0x06 } else { 0x02 }, 0, 30]);
    if level == 5 {
        body.push(0);
    }
    put_str(&mut body, &format!("topic-name-reject-{level}"));
    if let Some(topic) = will {
        if level == 5 {
            body.push(0);
        }
        put_str(&mut body, topic);
        put_str(&mut body, "will");
    }
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(&packet(0x10, body))?;
    let mut head = [0u8; 4];
    stream.read_exact(&mut head)?;
    let len = head[1] as usize;
    let mut rest = vec![0u8; (len + 2).saturating_sub(4)];
    stream.read_exact(&mut rest)?;
    Ok((stream, head))
}

fn check_topic_names(addr: &str) -> anyhow::Result<()> {
    for level in [4u8, 5] {
        for topic in ["a/+", "a/#", "a/b+c", "a/\0"] {
            let (mut stream, connack) = raw_connect(addr, level, None)?;
            anyhow::ensure!(connack[3] == 0, "level {level}: CONNECT refused");
            let mut body = Vec::new();
            put_str(&mut body, topic);
            body.extend([0, 1]);
            if level == 5 {
                body.push(0);
            }
            stream.write_all(&packet(0x32, body))?;
            let mut answer = Vec::new();
            // Ends with the broker closing the connection; a timeout is a failure.
            anyhow::ensure!(
                stream.read_to_end(&mut answer).is_ok(),
                "level {level}, PUBLISH {topic:?}: still connected, got {answer:02x?}"
            );
            let ok = if level == 5 {
                answer.first() == Some(&0xE0) && answer.get(2) == Some(&0x90)
            } else {
                answer.is_empty()
            };
            anyhow::ensure!(ok, "level {level}, PUBLISH {topic:?}: got {answer:02x?}");

            let (_, connack) = raw_connect(addr, level, Some(topic))?;
            let ok = if level == 5 { connack[3] == 0x90 } else { connack[3] != 0 };
            anyhow::ensure!(ok, "level {level}, Will {topic:?}: CONNACK {:#04x}", connack[3]);
        }
    }
    Ok(())
}

impl TestCase for TopicNameRejectTest {
    fn name(&self) -> &str {
        "topic_name_reject"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        match check_topic_names(&ctx.config.broker_addr) {
            Ok(()) => TestResult::passed(self.name(), "functional_v311", start.elapsed()),
            Err(e) => TestResult::failed(self.name(), "functional_v311", start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

//! Raw byte-stream conformance tests for `RABBIT/1.0` (`SPECS.md` v0.3.0).
//!
//! These tests drive `Burrow::handle_tunnel` directly over real async byte
//! streams (`TlsTunnel<tokio::io::DuplexStream>`) paired with raw stream I/O
//! on the client side, exercising framing, pre-allocation bounds, strict header
//! grammar, handshake negotiation, zero-initial lane credit, `Event-Seq` vs
//! `Seq`, one-way `ACK`/`CREDIT`, `DESCRIBE` metadata framing, actor-scoped
//! `Idem`, and `200 PONG` keepalive.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{duplex, AsyncWriteExt, BufReader, DuplexStream};

use rabbit_engine::burrow::Burrow;
use rabbit_engine::content::store::MenuItem;
use rabbit_engine::dispatch::idem_cache::IdemCache;
use rabbit_engine::protocol::error::ProtocolError;
use rabbit_engine::protocol::frame::Frame;
use rabbit_engine::transport::tls::{read_frame_from_stream, TlsTunnel};
use rabbit_engine::transport::tunnel::Tunnel;

/// Spawn a server burrow handling a byte-stream `TlsTunnel` over duplex I/O.
fn spawn_byte_stream_server(
    server: Arc<Burrow>,
) -> (
    DuplexStream,
    tokio::task::JoinHandle<Result<String, ProtocolError>>,
) {
    let (client_io, server_io) = duplex(128 * 1024);
    let handle = tokio::spawn(async move {
        let mut tunnel = TlsTunnel::new(server_io, "wire-client".into());
        server.handle_tunnel(&mut tunnel).await
    });
    (client_io, handle)
}

/// Connect an authenticated client over a real `TlsTunnel<DuplexStream>`.
async fn connect_auth_byte_stream(
    server: &Arc<Burrow>,
    client_name: &str,
) -> (
    TlsTunnel<DuplexStream>,
    tokio::task::JoinHandle<Result<String, ProtocolError>>,
) {
    let (client_io, handle) = spawn_byte_stream_server(Arc::clone(server));
    let mut client_tunnel = TlsTunnel::new(client_io, "server".into());
    let client_burrow = Burrow::in_memory(client_name);
    client_burrow
        .client_handshake(&mut client_tunnel)
        .await
        .expect("authenticated handshake over byte stream should succeed");
    (client_tunnel, handle)
}

// ── 1. Fragmented (1-byte) & coalesced reads ─────────────────────

#[tokio::test]
async fn byte_stream_fragmented_1byte_and_coalesced_frames() {
    let mut server = Burrow::in_memory("wire-frag");
    server.require_auth = false;
    server
        .content
        .register_menu("/", vec![MenuItem::local('0', "Readme", "/0/readme")]);
    server.content.register_text("/0/readme", "byte-stream-ok");
    let server = Arc::new(server);

    let (client_io, sh) = spawn_byte_stream_server(server);
    let (r, mut w) = tokio::io::split(client_io);
    let mut reader = BufReader::new(r);

    // Drip-feed HELLO one byte at a time.
    let raw_hello = b"HELLO RABBIT/1.0\r\nCaps: lanes,async\r\nEnd:\r\n";
    for &b in raw_hello {
        w.write_all(&[b]).await.unwrap();
        w.flush().await.unwrap();
        tokio::task::yield_now().await;
    }

    let hello_resp =
        tokio::time::timeout(Duration::from_secs(2), read_frame_from_stream(&mut reader))
            .await
            .expect("timed out waiting for 200 HELLO")
            .unwrap()
            .unwrap();
    assert_eq!(hello_resp.verb, "200");
    assert_eq!(hello_resp.args, vec!["HELLO"]);
    assert_eq!(hello_resp.header("Burrow-ID"), Some("anonymous"));
    assert_eq!(hello_resp.header("Session-Token"), None);

    // Send two coalesced requests in a single write_all.
    let coalesced = concat!(
        "LIST /\r\nLane: 1\r\nTxn: T-1\r\nEnd:\r\n",
        "FETCH /0/readme\r\nLane: 2\r\nTxn: T-2\r\nEnd:\r\n"
    );
    w.write_all(coalesced.as_bytes()).await.unwrap();
    w.flush().await.unwrap();

    let resp1 = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
    assert_eq!(resp1.verb, "200");
    assert_eq!(resp1.args, vec!["MENU"]);
    assert_eq!(resp1.header("Lane"), Some("1"));
    assert_eq!(resp1.header("Txn"), Some("T-1"));
    assert!(resp1.body.as_deref().unwrap().contains("0Readme"));

    let resp2 = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
    assert_eq!(resp2.verb, "200");
    assert_eq!(resp2.args, vec!["CONTENT"]);
    assert_eq!(resp2.header("Lane"), Some("2"));
    assert_eq!(resp2.header("Txn"), Some("T-2"));
    assert_eq!(resp2.body.as_deref(), Some("byte-stream-ok"));

    w.shutdown().await.unwrap();
    sh.await.unwrap().unwrap();
}

// ── 2. Pre-allocation Length bound ───────────────────────────────

#[tokio::test]
async fn pre_allocation_length_bound_rejects_without_body_bytes() {
    let mut server = Burrow::in_memory("wire-limit");
    server.require_auth = false;
    server.max_frame_bytes = 64;
    let server = Arc::new(server);

    let (client_io, sh) = spawn_byte_stream_server(server);
    let (r, mut w) = tokio::io::split(client_io);
    let mut reader = BufReader::new(r);

    // Complete anonymous handshake.
    w.write_all(b"HELLO RABBIT/1.0\r\nEnd:\r\n").await.unwrap();
    w.flush().await.unwrap();
    let hello_resp = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
    assert_eq!(hello_resp.verb, "200");

    // Declare an enormous Length with zero body bytes sent (and keep socket open).
    let oversized_headers =
        b"PUBLISH /q/test\r\nLane: 1\r\nTxn: T-big\r\nLength: 999999999\r\nEnd:\r\n";
    w.write_all(oversized_headers).await.unwrap();
    w.flush().await.unwrap();

    // Server rejects before allocating or awaiting body bytes.
    let err_resp =
        tokio::time::timeout(Duration::from_secs(2), read_frame_from_stream(&mut reader))
            .await
            .expect("server stalled waiting for oversized body")
            .unwrap()
            .unwrap();
    assert_eq!(err_resp.verb, "413");
    assert_eq!(err_resp.args, vec!["PAYLOAD", "TOO", "LARGE"]);

    w.shutdown().await.unwrap();
    let _ = sh.await;
}

// ── 3. Pre-allocation header bound ───────────────────────────────

#[tokio::test]
async fn pre_allocation_header_bound_rejects_oversized_header() {
    let mut server = Burrow::in_memory("wire-hdr-limit");
    server.require_auth = false;
    let server = Arc::new(server);

    let (client_io, sh) = spawn_byte_stream_server(server);
    let (r, mut w) = tokio::io::split(client_io);
    let mut reader = BufReader::new(r);

    // Send >64 KiB of header data without completing End:.
    let mut blob = Vec::with_capacity(70_000);
    blob.extend_from_slice(b"HELLO RABBIT/1.0\r\n");
    for i in 0..800 {
        blob.extend_from_slice(format!("X-Pad-{}: {}\r\n", i, "A".repeat(80)).as_bytes());
    }
    let _ = w.write_all(&blob).await;
    let _ = w.flush().await;

    let err_resp =
        tokio::time::timeout(Duration::from_secs(2), read_frame_from_stream(&mut reader))
            .await
            .expect("server stalled on oversized header")
            .unwrap()
            .unwrap();
    assert_eq!(err_resp.verb, "413");

    let _ = w.shutdown().await;
    let _ = sh.await;
}

// ── 4. Strict header grammar rejections ──────────────────────────

#[test]
fn strict_header_grammar_rejects_malformed_wire_frames() {
    let invalid_cases: &[(&str, &[u8])] = &[
        ("bare LF in header", b"PING\nLane: 0\nEnd:\n"),
        ("bare CR inside header", b"PING\r\nLane: 0\rbad\r\nEnd:\r\n"),
        (
            "duplicate core singleton header",
            b"PING\r\nLane: 0\r\nLane: 0\r\nEnd:\r\n",
        ),
        (
            "missing space after header colon",
            b"PING\r\nLane:0\r\nEnd:\r\n",
        ),
        (
            "removed Transfer header",
            b"FETCH /9/logo\r\nLane: 1\r\nTransfer: base64\r\nEnd:\r\n",
        ),
        (
            "removed Part header",
            b"200 CONTENT\r\nLane: 1\r\nPart: BEGIN\r\nEnd:\r\n",
        ),
        (
            "leading-zero Length",
            b"PUBLISH /q/x\r\nLane: 1\r\nLength: 05\r\nEnd:\r\nhello",
        ),
    ];

    for (label, raw) in invalid_cases {
        let res = Frame::parse_prefix(raw, 65_536, 1_048_576);
        assert!(
            matches!(res, Err(ProtocolError::BadRequest(_))),
            "case '{}' should fail with 400 BadRequest, got {:?}",
            label,
            res
        );
    }

    // Trailing body bytes with Length omitted must fail full-buffer parse.
    let trailing_body = "PING\r\nLane: 0\r\nEnd:\r\nsurplus";
    assert!(matches!(
        Frame::parse(trailing_body),
        Err(ProtocolError::BadRequest(_))
    ));

    // Incomplete prefix returns Ok(None) instead of erroring.
    assert!(matches!(
        Frame::parse_prefix(b"PING\r\nLane: 0\r\n", 65_536, 1_048_576),
        Ok(None)
    ));
}

// ── 5. Opaque Length-framed body containing End:\r\n and bare LF ─

#[tokio::test]
async fn body_containing_end_marker_and_bare_lf_framed_by_length() {
    let server = Arc::new(Burrow::in_memory("wire-opaque"));
    let (mut client, sh) = connect_auth_byte_stream(&server, "opaque-peer").await;

    // Subscribe and grant credit on lane 1.
    let mut sub = Frame::with_args("SUBSCRIBE", vec!["/q/opaque".into()]);
    sub.set_header("Lane", "1");
    sub.set_header("Txn", "T-sub");
    client.send_frame(&sub).await.unwrap();
    let sub_resp = client.recv_frame().await.unwrap().unwrap();
    assert_eq!(sub_resp.verb, "200");

    let mut credit = Frame::new("CREDIT");
    credit.set_header("Lane", "1");
    credit.set_header("Credit", "+4");
    client.send_frame(&credit).await.unwrap();

    // Publish a payload containing bare LF, embedded End:\r\n, and fake headers.
    let tricky_body = "line1\nEnd:\r\nLength: 999\r\nPING\r\nEnd:\r\ntail";
    let mut pub_frame = Frame::with_args("PUBLISH", vec!["/q/opaque".into()]);
    pub_frame.set_header("Lane", "2");
    pub_frame.set_header("Txn", "T-pub");
    pub_frame.set_body(tricky_body);
    client.send_frame(&pub_frame).await.unwrap();

    // Immediately follow with PING to prove stream framing stayed synchronized.
    let mut ping = Frame::new("PING");
    ping.set_header("Lane", "0");
    client.send_frame(&ping).await.unwrap();

    let mut saw_done = false;
    let mut saw_event = false;
    let mut saw_pong = false;
    for _ in 0..3 {
        let f = tokio::time::timeout(Duration::from_secs(2), client.recv_frame())
            .await
            .expect("timed out reading responses")
            .unwrap()
            .unwrap();
        match f.verb.as_str() {
            "204" => saw_done = true,
            "EVENT" => {
                assert_eq!(f.body.as_deref(), Some(tricky_body));
                assert_eq!(f.header("Lane"), Some("1"));
                assert_eq!(f.header("Seq"), Some("1"));
                assert_eq!(f.header("Event-Seq"), Some("1"));
                saw_event = true;
            }
            "200" if f.args.first().map(|s| s.as_str()) == Some("PONG") => {
                assert_eq!(f.header("Lane"), Some("0"));
                saw_pong = true;
            }
            other => panic!("unexpected frame: {} {:?}", other, f.args),
        }
    }
    assert!(saw_done && saw_event && saw_pong);

    client.close().await.unwrap();
    sh.await.unwrap().unwrap();
}

// ── 6. Anonymous HELLO omits Session-Token and negotiates Caps ───

#[tokio::test]
async fn anonymous_hello_omits_session_token_and_negotiates_caps() {
    let mut server = Burrow::in_memory("wire-caps");
    server.require_auth = false;
    let server = Arc::new(server);

    // Case A: reordered caps with unknown future token -> canonical "lanes,async".
    {
        let (client_io, sh) = spawn_byte_stream_server(Arc::clone(&server));
        let (r, mut w) = tokio::io::split(client_io);
        let mut reader = BufReader::new(r);

        w.write_all(b"HELLO RABBIT/1.0\r\nCaps: async, future-ext, lanes\r\nEnd:\r\n")
            .await
            .unwrap();
        w.flush().await.unwrap();

        let resp = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
        assert_eq!(resp.verb, "200");
        assert_eq!(resp.args, vec!["HELLO"]);
        assert_eq!(resp.header("Burrow-ID"), Some("anonymous"));
        assert_eq!(resp.header("Session-Token"), None);
        assert_eq!(resp.header("Caps"), Some("lanes,async"));

        w.shutdown().await.unwrap();
        sh.await.unwrap().unwrap();
    }

    // Case B: disjoint unknown caps -> Caps header omitted.
    {
        let (client_io, sh) = spawn_byte_stream_server(Arc::clone(&server));
        let (r, mut w) = tokio::io::split(client_io);
        let mut reader = BufReader::new(r);

        w.write_all(b"HELLO RABBIT/1.0\r\nCaps: experimental-only\r\nEnd:\r\n")
            .await
            .unwrap();
        w.flush().await.unwrap();

        let resp = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
        assert_eq!(resp.verb, "200");
        assert_eq!(resp.header("Session-Token"), None);
        assert_eq!(resp.header("Caps"), None);

        w.shutdown().await.unwrap();
        sh.await.unwrap().unwrap();
    }
}

// ── 7. Pre-establishment refusal sends 431 BAD-HELLO ─────────────

#[tokio::test]
async fn pre_establishment_refusal_sends_431_bad_hello() {
    // Bad protocol version.
    {
        let server = Arc::new(Burrow::in_memory("wire-refuse-ver"));
        let (client_io, sh) = spawn_byte_stream_server(server);
        let (r, mut w) = tokio::io::split(client_io);
        let mut reader = BufReader::new(r);

        w.write_all(b"HELLO RABBIT/2.0\r\nEnd:\r\n").await.unwrap();
        w.flush().await.unwrap();

        let resp = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
        assert_eq!(resp.verb, "431");
        assert_eq!(resp.args, vec!["BAD-HELLO"]);

        // Server closes stream after refusal.
        let eof = read_frame_from_stream(&mut reader).await.unwrap();
        assert!(eof.is_none());
        assert!(sh.await.unwrap().is_err());
    }

    // Auth-required server receiving HELLO without Burrow-ID.
    {
        let server = Arc::new(Burrow::in_memory("wire-refuse-id"));
        let (client_io, sh) = spawn_byte_stream_server(server);
        let (r, mut w) = tokio::io::split(client_io);
        let mut reader = BufReader::new(r);

        w.write_all(b"HELLO RABBIT/1.0\r\nCaps: lanes,async\r\nEnd:\r\n")
            .await
            .unwrap();
        w.flush().await.unwrap();

        let resp = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
        assert_eq!(resp.verb, "431");
        assert_eq!(resp.args, vec!["BAD-HELLO"]);

        let eof = read_frame_from_stream(&mut reader).await.unwrap();
        assert!(eof.is_none());
        assert!(sh.await.unwrap().is_err());
    }
}

// ── 8. Zero-initial lane credit pacing and one-way ACK / CREDIT ──

#[tokio::test]
async fn zero_initial_credit_pacing_and_one_way_ack_credit() {
    let server = Arc::new(Burrow::in_memory("wire-credit"));
    let (mut client, sh) = connect_auth_byte_stream(&server, "credit-peer").await;

    // Subscribe on lane 3.
    let mut sub = Frame::with_args("SUBSCRIBE", vec!["/q/stream".into()]);
    sub.set_header("Lane", "3");
    sub.set_header("Txn", "T-1");
    client.send_frame(&sub).await.unwrap();
    let sub_resp = client.recv_frame().await.unwrap().unwrap();
    assert_eq!(sub_resp.verb, "200");
    assert_eq!(sub_resp.args, vec!["SUBSCRIBED"]);
    assert_eq!(sub_resp.header("Lane"), Some("3"));
    assert_eq!(sub_resp.header("Txn"), Some("T-1"));

    // Publish 3 events while lane 3 has zero send credit.
    for msg in ["m1", "m2", "m3"] {
        let mut p = Frame::with_args("PUBLISH", vec!["/q/stream".into()]);
        p.set_header("Lane", "4");
        p.set_body(msg);
        client.send_frame(&p).await.unwrap();
        let done = client.recv_frame().await.unwrap().unwrap();
        assert_eq!(done.verb, "204");
    }

    // No EVENTs may arrive before CREDIT is granted.
    let stalled = tokio::time::timeout(Duration::from_millis(120), client.recv_frame()).await;
    assert!(stalled.is_err(), "events arrived before CREDIT was granted");

    // Grant +1 credit: one-way (no 200 OK), flushes only m1.
    let mut c1 = Frame::new("CREDIT");
    c1.set_header("Lane", "3");
    c1.set_header("Credit", "+1");
    client.send_frame(&c1).await.unwrap();

    let ev1 = tokio::time::timeout(Duration::from_secs(2), client.recv_frame())
        .await
        .expect("timed out waiting for m1")
        .unwrap()
        .unwrap();
    assert_eq!(ev1.verb, "EVENT");
    assert_eq!(ev1.header("Lane"), Some("3"));
    assert_eq!(ev1.header("Seq"), Some("1"));
    assert_eq!(ev1.header("Event-Seq"), Some("1"));
    assert_eq!(ev1.body.as_deref(), Some("m1"));

    // m2 remains queued until more credit is granted.
    let still_held = tokio::time::timeout(Duration::from_millis(100), client.recv_frame()).await;
    assert!(still_held.is_err(), "m2 arrived with zero remaining credit");

    // Grant +2 credit: flushes m2 and m3.
    let mut c2 = Frame::new("CREDIT");
    c2.set_header("Lane", "3");
    c2.set_header("Credit", "+2");
    client.send_frame(&c2).await.unwrap();

    let ev2 = client.recv_frame().await.unwrap().unwrap();
    assert_eq!(ev2.verb, "EVENT");
    assert_eq!(ev2.header("Seq"), Some("2"));
    assert_eq!(ev2.header("Event-Seq"), Some("2"));
    assert_eq!(ev2.body.as_deref(), Some("m2"));

    let ev3 = client.recv_frame().await.unwrap().unwrap();
    assert_eq!(ev3.verb, "EVENT");
    assert_eq!(ev3.header("Seq"), Some("3"));
    assert_eq!(ev3.header("Event-Seq"), Some("3"));
    assert_eq!(ev3.body.as_deref(), Some("m3"));

    // Cumulative ACK for Seq 3 is one-way (produces no reply frame).
    let mut ack = Frame::new("ACK");
    ack.set_header("Lane", "3");
    ack.set_header("ACK", "3");
    client.send_frame(&ack).await.unwrap();

    // Immediately follow with PING -> next frame must be 200 PONG.
    let mut ping = Frame::new("PING");
    ping.set_header("Lane", "0");
    client.send_frame(&ping).await.unwrap();
    let pong = client.recv_frame().await.unwrap().unwrap();
    assert_eq!(pong.verb, "200");
    assert_eq!(pong.args, vec!["PONG"]);
    assert_eq!(pong.header("Lane"), Some("0"));

    // Invalid ACK for an unsent sequence returns 400 correlated to lane 3.
    let mut bad_ack = Frame::new("ACK");
    bad_ack.set_header("Lane", "3");
    bad_ack.set_header("ACK", "99");
    client.send_frame(&bad_ack).await.unwrap();
    let err = client.recv_frame().await.unwrap().unwrap();
    assert_eq!(err.verb, "400");
    assert_eq!(err.header("Lane"), Some("3"));

    client.close().await.unwrap();
    sh.await.unwrap().unwrap();
}

// ── 9. Reconnect + Since replay: fresh lane Seq vs topic Event-Seq ─

#[tokio::test]
async fn reconnect_since_replay_resets_lane_seq_and_preserves_event_seq() {
    let server = Arc::new(Burrow::in_memory("wire-replay"));

    // Seed 4 events via first session.
    {
        let (mut pub_client, sh) = connect_auth_byte_stream(&server, "seeder").await;
        for i in 1..=4 {
            let mut p = Frame::with_args("PUBLISH", vec!["/q/history".into()]);
            p.set_body(format!("hist-{}", i));
            pub_client.send_frame(&p).await.unwrap();
            let done = pub_client.recv_frame().await.unwrap().unwrap();
            assert_eq!(done.verb, "204");
        }
        pub_client.close().await.unwrap();
        sh.await.unwrap().unwrap();
    }

    // Reconnect in a new session and subscribe with Since: 2 on lane 7.
    let (mut sub_client, sh) = connect_auth_byte_stream(&server, "replayer").await;
    let mut sub = Frame::with_args("SUBSCRIBE", vec!["/q/history".into()]);
    sub.set_header("Lane", "7");
    sub.set_header("Since", "2");
    sub.set_header("Txn", "T-r");
    sub_client.send_frame(&sub).await.unwrap();

    let resp = sub_client.recv_frame().await.unwrap().unwrap();
    assert_eq!(resp.verb, "200");
    assert_eq!(resp.args, vec!["SUBSCRIBED"]);

    // Replay events stay queued until CREDIT is sent.
    let held = tokio::time::timeout(Duration::from_millis(100), sub_client.recv_frame()).await;
    assert!(held.is_err(), "replay events arrived before CREDIT");

    let mut credit = Frame::new("CREDIT");
    credit.set_header("Lane", "7");
    credit.set_header("Credit", "+2");
    sub_client.send_frame(&credit).await.unwrap();

    let ev1 = sub_client.recv_frame().await.unwrap().unwrap();
    assert_eq!(ev1.verb, "EVENT");
    assert_eq!(ev1.header("Lane"), Some("7"));
    assert_eq!(ev1.header("Seq"), Some("1"));
    assert_eq!(ev1.header("Event-Seq"), Some("3"));
    assert_eq!(ev1.body.as_deref(), Some("hist-3"));

    let ev2 = sub_client.recv_frame().await.unwrap().unwrap();
    assert_eq!(ev2.verb, "EVENT");
    assert_eq!(ev2.header("Lane"), Some("7"));
    assert_eq!(ev2.header("Seq"), Some("2"));
    assert_eq!(ev2.header("Event-Seq"), Some("4"));
    assert_eq!(ev2.body.as_deref(), Some("hist-4"));

    sub_client.close().await.unwrap();
    sh.await.unwrap().unwrap();
}

// ── 10. DESCRIBE Content-Length & binary Encoding: base64 sync ───

#[tokio::test]
async fn describe_meta_uses_content_length_and_keeps_stream_in_sync() {
    let mut server = Burrow::in_memory("wire-meta");
    server.require_auth = false;
    server
        .content
        .register_text("/0/readme", "Metadata sync verified.");
    server
        .content
        .register_binary("/9/logo", vec![0x89, 0x50, 0x4E, 0x47], "image/png");
    let server = Arc::new(server);

    let (client_io, sh) = spawn_byte_stream_server(server);
    let (r, mut w) = tokio::io::split(client_io);
    let mut reader = BufReader::new(r);

    w.write_all(b"HELLO RABBIT/1.0\r\nEnd:\r\n").await.unwrap();
    w.flush().await.unwrap();
    let _ = read_frame_from_stream(&mut reader).await.unwrap().unwrap();

    // Pipeline DESCRIBE and FETCH for both text and binary items back-to-back.
    let pipeline = concat!(
        "DESCRIBE /0/readme\r\nLane: 1\r\nTxn: T-1\r\nEnd:\r\n",
        "FETCH /0/readme\r\nLane: 1\r\nTxn: T-2\r\nEnd:\r\n",
        "DESCRIBE /9/logo\r\nLane: 2\r\nTxn: T-3\r\nEnd:\r\n",
        "FETCH /9/logo\r\nLane: 2\r\nTxn: T-4\r\nEnd:\r\n"
    );
    w.write_all(pipeline.as_bytes()).await.unwrap();
    w.flush().await.unwrap();

    let m1 = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
    assert_eq!(m1.verb, "200");
    assert_eq!(m1.args, vec!["META"]);
    assert_eq!(m1.header("Length"), None);
    assert_eq!(
        m1.header("Content-Length"),
        Some("23") // "Metadata sync verified.".len()
    );
    assert!(m1.body.is_none());

    let f1 = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
    assert_eq!(f1.verb, "200");
    assert_eq!(f1.args, vec!["CONTENT"]);
    assert_eq!(f1.header("Txn"), Some("T-2"));
    assert_eq!(f1.body.as_deref(), Some("Metadata sync verified."));

    let m2 = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
    assert_eq!(m2.verb, "200");
    assert_eq!(m2.args, vec!["META"]);
    assert_eq!(m2.header("Type"), Some("binary"));
    assert_eq!(m2.header("Length"), None);
    assert_eq!(m2.header("Content-Length"), Some("4"));
    assert!(m2.body.is_none());

    let f2 = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
    assert_eq!(f2.verb, "200");
    assert_eq!(f2.args, vec!["CONTENT"]);
    assert_eq!(f2.header("Encoding"), Some("base64"));
    assert_eq!(f2.header("Transfer"), None);
    assert_eq!(f2.header("View"), Some("image/png"));
    assert_eq!(f2.body.as_deref(), Some("iVBORw=="));

    w.shutdown().await.unwrap();
    sh.await.unwrap().unwrap();
}

// ── 11. Actor-scoped Idem hit, 409 CONFLICT, and peer isolation ──

#[tokio::test]
async fn actor_scoped_idem_hit_conflict_and_peer_isolation_over_wire() {
    let mut server = Burrow::in_memory("wire-idem");
    server.idem_cache = IdemCache::new(60);
    let server = Arc::new(server);

    let (mut alice, h_alice) = connect_auth_byte_stream(&server, "alice").await;
    let (mut bob, h_bob) = connect_auth_byte_stream(&server, "bob").await;

    // 1. Alice publishes with Idem: k1 -> 204 DONE, 1 event in topic.
    let mut p1 = Frame::with_args("PUBLISH", vec!["/q/idem".into()]);
    p1.set_header("Lane", "1");
    p1.set_header("Txn", "T-1");
    p1.set_header("Idem", "k1");
    p1.set_body("alpha");
    alice.send_frame(&p1).await.unwrap();
    let r1 = alice.recv_frame().await.unwrap().unwrap();
    assert_eq!(r1.verb, "204");
    assert_eq!(r1.header("Lane"), Some("1"));
    assert_eq!(r1.header("Txn"), Some("T-1"));
    assert_eq!(server.events.event_count("/q/idem"), 1);

    // 2. Alice retries exact same request on a new lane/txn -> cache hit, still 1 event.
    let mut p2 = Frame::with_args("PUBLISH", vec!["/q/idem".into()]);
    p2.set_header("Lane", "2");
    p2.set_header("Txn", "T-2");
    p2.set_header("Idem", "k1");
    p2.set_body("alpha");
    alice.send_frame(&p2).await.unwrap();
    let r2 = alice.recv_frame().await.unwrap().unwrap();
    assert_eq!(r2.verb, "204");
    assert_eq!(r2.header("Lane"), Some("2"));
    assert_eq!(r2.header("Txn"), Some("T-2"));
    assert_eq!(server.events.event_count("/q/idem"), 1);

    // 3. Alice reuses Idem: k1 with an altered body -> 409 CONFLICT, still 1 event.
    let mut p3 = Frame::with_args("PUBLISH", vec!["/q/idem".into()]);
    p3.set_header("Lane", "3");
    p3.set_header("Txn", "T-3");
    p3.set_header("Idem", "k1");
    p3.set_body("beta");
    alice.send_frame(&p3).await.unwrap();
    let r3 = alice.recv_frame().await.unwrap().unwrap();
    assert_eq!(r3.verb, "409");
    assert_eq!(r3.args, vec!["CONFLICT"]);
    assert_eq!(r3.header("Lane"), Some("3"));
    assert_eq!(r3.header("Txn"), Some("T-3"));
    assert_eq!(server.events.event_count("/q/idem"), 1);

    // 4. Bob uses the same Idem token k1 -> isolated to Bob, succeeds, now 2 events.
    let mut pb = Frame::with_args("PUBLISH", vec!["/q/idem".into()]);
    pb.set_header("Lane", "1");
    pb.set_header("Txn", "T-b");
    pb.set_header("Idem", "k1");
    pb.set_body("bob-msg");
    bob.send_frame(&pb).await.unwrap();
    let rb = bob.recv_frame().await.unwrap().unwrap();
    assert_eq!(rb.verb, "204");
    assert_eq!(server.events.event_count("/q/idem"), 2);

    alice.close().await.unwrap();
    bob.close().await.unwrap();
    h_alice.await.unwrap().unwrap();
    h_bob.await.unwrap().unwrap();
}

// ── 12. Keepalive PING + 200 PONG over byte stream ───────────────

#[tokio::test]
async fn keepalive_ping_and_200_pong_over_byte_stream() {
    let mut server = Burrow::in_memory("wire-ka");
    server.require_auth = false;
    server.keepalive_secs = 1;
    let server = Arc::new(server);

    let (client_io, sh) = spawn_byte_stream_server(server);
    let (r, mut w) = tokio::io::split(client_io);
    let mut reader = BufReader::new(r);

    w.write_all(b"HELLO RABBIT/1.0\r\nEnd:\r\n").await.unwrap();
    w.flush().await.unwrap();
    let _ = read_frame_from_stream(&mut reader).await.unwrap().unwrap();

    // Receive 3 PINGs and answer each with raw `200 PONG` on Lane 0.
    // Answering resets missed_pongs so the server never drops the tunnel.
    for _ in 0..3 {
        let ping =
            tokio::time::timeout(Duration::from_secs(3), read_frame_from_stream(&mut reader))
                .await
                .expect("timed out waiting for server PING")
                .unwrap()
                .unwrap();
        assert_eq!(ping.verb, "PING");
        assert_eq!(ping.header("Lane"), Some("0"));

        w.write_all(b"200 PONG\r\nLane: 0\r\nEnd:\r\n")
            .await
            .unwrap();
        w.flush().await.unwrap();
    }

    // Tunnel remains open for normal requests after 3 keepalive cycles.
    w.write_all(b"PING\r\nLane: 0\r\nEnd:\r\n").await.unwrap();
    w.flush().await.unwrap();
    let pong = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
    assert_eq!(pong.verb, "200");
    assert_eq!(pong.args, vec!["PONG"]);

    w.shutdown().await.unwrap();
    sh.await.unwrap().unwrap();
}

// ── 13. Unknown verb returns 501 NOT IMPLEMENTED ─────────────────

#[tokio::test]
async fn unknown_verb_returns_501_not_implemented() {
    let mut server = Burrow::in_memory("wire-501");
    server.require_auth = false;
    let server = Arc::new(server);

    let (client_io, sh) = spawn_byte_stream_server(server);
    let (r, mut w) = tokio::io::split(client_io);
    let mut reader = BufReader::new(r);

    w.write_all(b"HELLO RABBIT/1.0\r\nEnd:\r\n").await.unwrap();
    w.flush().await.unwrap();
    let _ = read_frame_from_stream(&mut reader).await.unwrap().unwrap();

    w.write_all(b"EXPLODE /\r\nLane: 4\r\nTxn: T-9\r\nEnd:\r\n")
        .await
        .unwrap();
    w.flush().await.unwrap();

    let resp = read_frame_from_stream(&mut reader).await.unwrap().unwrap();
    assert_eq!(resp.verb, "501");
    assert_eq!(resp.args, vec!["NOT", "IMPLEMENTED"]);
    assert_eq!(resp.header("Lane"), Some("4"));
    assert_eq!(resp.header("Txn"), Some("T-9"));

    w.shutdown().await.unwrap();
    sh.await.unwrap().unwrap();
}

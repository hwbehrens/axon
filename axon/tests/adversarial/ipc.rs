use crate::*;

// =========================================================================
// §1 Concurrent IPC flood
// =========================================================================

/// 50 concurrent clients each send 10 rapid status commands.
/// Server must handle all without panics, deadlocks, or lost replies.
#[tokio::test]
async fn concurrent_ipc_flood() {
    let result = tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempdir().unwrap();
        let socket_path = dir.path().join("axon.sock");
        let (server, mut cmd_rx) =
            IpcServer::bind(socket_path.clone(), 128, IpcServerConfig::default())
                .await
                .unwrap();

        let num_clients = 50;
        let cmds_per_client = 10;

        // Spawn command handler — replies with Status for every command.
        let server_for_handler = server.clone();
        let handler = tokio::spawn(async move {
            let mut count = 0u64;
            while let Some(evt) = cmd_rx.recv().await {
                count += 1;
                let _ = server_for_handler
                    .send_reply(
                        evt.client_id,
                        &DaemonReply::Status {
                            ok: true,
                            uptime_secs: count,
                            peers_connected: 0,
                            messages_sent: 0,
                            messages_received: 0,
                            crypto_policy: None,
                            req_id: None,
                        },
                    )
                    .await;
            }
            count
        });

        // Spawn 50 clients, each sending 10 commands.
        // Each client interleaves send/read to avoid overflowing the
        // internal command channel (bounded at 256).
        let mut client_handles = Vec::new();
        for _ in 0..num_clients {
            let path = socket_path.clone();
            client_handles.push(tokio::spawn(async move {
                let stream = UnixStream::connect(&path).await.unwrap();
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);

                let mut replies = 0;
                let mut line = String::new();
                for _ in 0..cmds_per_client {
                    write_half
                        .write_all(b"{\"cmd\":\"status\"}\n")
                        .await
                        .unwrap();
                    line.clear();
                    reader.read_line(&mut line).await.unwrap();
                    let v: Value = serde_json::from_str(line.trim()).unwrap();
                    assert_eq!(v["ok"], true, "reply should have ok=true");
                    replies += 1;
                }
                replies
            }));
        }

        let mut total_replies = 0;
        for handle in client_handles {
            let count = handle.await.unwrap();
            total_replies += count;
        }

        assert_eq!(
            total_replies,
            num_clients * cmds_per_client,
            "every client must receive all its replies"
        );

        // The accept loop and per-client tasks are spawned (not owned),
        // so the command channel won't close just from dropping the server.
        // Abort the handler to avoid blocking.
        handler.abort();
        drop(server);
    })
    .await;

    assert!(result.is_ok(), "concurrent_ipc_flood timed out (30s)");
}

// =========================================================================
// §3 IPC malformed input resilience
// =========================================================================

/// Server survives UTF-8-safe malformed IPC inputs (empty, unknown command,
/// partial JSON, null bytes). Overlong-line and non-UTF8 cases are covered
/// by dedicated tests in `ipc_framing.rs`.
#[tokio::test]
async fn ipc_malformed_input_resilience() {
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        let dir = tempdir().unwrap();
        let socket_path = dir.path().join("axon.sock");
        let (server, mut cmd_rx) =
            IpcServer::bind(socket_path.clone(), 64, IpcServerConfig::default())
                .await
                .unwrap();

        // Spawn handler for valid commands.
        let server_clone = server.clone();
        let handler = tokio::spawn(async move {
            while let Some(evt) = cmd_rx.recv().await {
                let _ = server_clone
                    .send_reply(
                        evt.client_id,
                        &DaemonReply::Status {
                            ok: true,
                            uptime_secs: 42,
                            peers_connected: 0,
                            messages_sent: 0,
                            messages_received: 0,
                            crypto_policy: None,
                            req_id: None,
                        },
                    )
                    .await;
            }
        });

        // --- UTF-8–safe malformed inputs on a single connection ---
        {
            let stream = UnixStream::connect(&socket_path).await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);

            let malformed_inputs: Vec<&[u8]> = vec![
                // Empty string
                b"\n",
                // Valid JSON but not a valid command
                b"{\"cmd\":\"nonexistent\"}\n",
                // Partial JSON
                b"{\"cmd\":\"sta\n",
                // Null bytes (valid UTF-8)
                b"\0\0\0\n",
            ];

            for input in &malformed_inputs {
                write_half.write_all(input).await.unwrap();
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert!(
                    line.contains("\"ok\":false"),
                    "malformed input should get error reply, got: {line}"
                );
            }
        }

        drop(server);
        handler.abort();
    })
    .await;

    assert!(
        result.is_ok(),
        "ipc_malformed_input_resilience timed out (10s)"
    );
}

// =========================================================================
// §7 IPC client disconnect under load
// =========================================================================

/// Some clients disconnect abruptly while others keep working.
/// Surviving clients and broadcast_inbound must continue functioning.
#[tokio::test]
async fn ipc_client_disconnect_under_load() {
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        let dir = tempdir().unwrap();
        let socket_path = dir.path().join("axon.sock");
        let (server, mut cmd_rx) =
            IpcServer::bind(socket_path.clone(), 64, IpcServerConfig::default())
                .await
                .unwrap();

        // Spawn command handler.
        let server_for_handler = server.clone();
        let handler = tokio::spawn(async move {
            while let Some(evt) = cmd_rx.recv().await {
                let _ = server_for_handler
                    .send_reply(
                        evt.client_id,
                        &DaemonReply::Status {
                            ok: true,
                            uptime_secs: 1,
                            peers_connected: 0,
                            messages_sent: 0,
                            messages_received: 0,
                            crypto_policy: None,
                            req_id: None,
                        },
                    )
                    .await;
            }
        });

        // Connect 10 clients — first 5 will disconnect, last 5 will survive.
        let mut disconnect_streams = Vec::new();
        let mut surviving_streams = Vec::new();

        for _ in 0..5 {
            disconnect_streams.push(UnixStream::connect(&socket_path).await.unwrap());
        }
        for _ in 0..5 {
            surviving_streams.push(UnixStream::connect(&socket_path).await.unwrap());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            server.client_count().await,
            10,
            "all 10 clients should be connected"
        );

        // Abruptly disconnect 5 clients concurrently while surviving clients
        // issue commands and await replies.
        let mut send_handles = Vec::new();
        for mut stream in surviving_streams {
            send_handles.push(tokio::spawn(async move {
                stream.write_all(b"{\"cmd\":\"status\"}\n").await.unwrap();
                let mut line = String::new();
                let mut reader = BufReader::new(&mut stream);
                reader.read_line(&mut line).await.unwrap();
                let v: Value = serde_json::from_str(line.trim()).unwrap();
                assert_eq!(v["ok"], true, "surviving client must receive reply");
                stream
            }));
        }

        // Drop the 5 disconnect clients abruptly mid-flight.
        drop(disconnect_streams);

        let mut surviving_streams = Vec::new();
        for handle in send_handles {
            surviving_streams.push(handle.await.unwrap());
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.client_count().await > 5 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(server.client_count().await, 5);

        // Broadcast should reach surviving clients.
        let envelope = Envelope::new(
            agent_a(),
            agent_b(),
            MessageKind::Message,
            json!({"topic": "meta.status", "data": {}}),
        );
        server.broadcast_inbound(&envelope).await.unwrap();

        for stream in &mut surviving_streams {
            let mut line = String::new();
            let mut reader = BufReader::new(stream);
            reader.read_line(&mut line).await.unwrap();
            assert!(
                line.contains("\"event\":\"inbound\""),
                "surviving client must receive broadcast"
            );
        }

        server.shutdown().await.unwrap();
        handler.abort();
    })
    .await;

    assert!(
        result.is_ok(),
        "ipc_client_disconnect_under_load timed out (15s)"
    );
}

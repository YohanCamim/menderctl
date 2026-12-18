//! Port forwarding against a fake Mender server and device.

use std::{collections::HashMap, time::Duration};

use futures_util::{SinkExt, StreamExt};
use menderctl::{
    api::MenderApi,
    portforward,
    protocol::{Accept, PROTO_CONTROL, PROTO_PORT_FORWARD_V2, PortForwardOpen, ProtoMessage},
};
use rmpv::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_tungstenite::{accept_async, tungstenite::Message};

// The remote port selects how the fake device behaves.
const REFUSED: u16 = 1;
const DROPS_SESSION: u16 = 2;
const FLOODS: u16 = 3;
const ECHOES_LATE: u16 = 4;
const ECHOES: u16 = 7;

const FLOOD_MESSAGES: usize = 400;
const FLOOD_SIZE: usize = 64 * 1024;

#[derive(serde::Serialize)]
struct DeviceError {
    err: &'static str,
    msgtype: &'static str,
}

async fn serve_device(socket: TcpStream) {
    let mut socket = accept_async(socket).await.unwrap();
    let mut connections = HashMap::new();
    while let Some(Ok(message)) = socket.next().await {
        let Message::Binary(bytes) = message else {
            continue;
        };
        let message = ProtoMessage::decode(&bytes).unwrap();
        let id = message.string_property("connection_id").unwrap_or_default();
        let reply = |kind: &str, body: Vec<u8>| {
            let message = ProtoMessage::new(PROTO_PORT_FORWARD_V2, kind)
                .with_property("connection_id", Value::from(id.clone()))
                .with_body(body);
            Message::Binary(message.encode().unwrap().into())
        };
        let mut replies = Vec::new();
        match message.header.message_type.as_str() {
            "open" => {
                let accept = rmp_serde::to_vec_named(&Accept {
                    version: 1,
                    protocols: vec![PROTO_PORT_FORWARD_V2],
                })
                .unwrap();
                let accept = ProtoMessage::new(PROTO_CONTROL, "accept")
                    .with_session("session")
                    .with_body(accept);
                replies.push(Message::Binary(accept.encode().unwrap().into()));
            }
            "new" => {
                let port = rmp_serde::from_slice::<PortForwardOpen>(&message.body)
                    .unwrap()
                    .remote_port;
                if port == REFUSED {
                    // Like mender-connect, the error does not name the connection.
                    let error = rmp_serde::to_vec_named(&DeviceError {
                        err: "connection refused",
                        msgtype: "new",
                    })
                    .unwrap();
                    let error = ProtoMessage::new(PROTO_PORT_FORWARD_V2, "error").with_body(error);
                    replies.push(Message::Binary(error.encode().unwrap().into()));
                } else {
                    connections.insert(id.clone(), port);
                    replies.push(reply("new", Vec::new()));
                }
            }
            "forward" => match connections.get(&id).copied() {
                Some(DROPS_SESSION) => return,
                Some(FLOODS) => {
                    for _ in 0..FLOOD_MESSAGES {
                        replies.push(reply("forward", vec![b'x'; FLOOD_SIZE]));
                    }
                }
                Some(ECHOES_LATE) => {
                    sleep(Duration::from_millis(200)).await;
                    replies.push(reply("forward", message.body.clone()));
                }
                _ => replies.push(reply("forward", message.body.clone())),
            },
            _ => {}
        }
        for reply in replies {
            if socket.send(reply).await.is_err() {
                return;
            }
        }
    }
}

async fn serve_request(mut socket: TcpStream) {
    let mut buffer = [0_u8; 8192];
    let read = socket.peek(&mut buffer).await.unwrap();
    let request = String::from_utf8_lossy(&buffer[..read]).to_lowercase();
    if request.contains("upgrade: websocket") {
        return serve_device(socket).await;
    }
    let _ = socket.read(&mut buffer).await;
    let body = r#"{"status":"connected"}"#;
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
}

/// Forward one local port to each `protocol/remote port`, in order.
async fn forward(targets: &[(&str, u16)]) -> (Vec<u16>, JoinHandle<anyhow::Result<()>>) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (socket, _) = server.accept().await.unwrap();
            tokio::spawn(serve_request(socket));
        }
    });
    let mut ports = Vec::new();
    let mut mappings = Vec::new();
    for (protocol, remote) in targets {
        let port = if *protocol == "udp" {
            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            socket.local_addr().unwrap().port()
        } else {
            let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
            socket.local_addr().unwrap().port()
        };
        ports.push(port);
        mappings.push(format!("{protocol}/{port}:{remote}"));
    }
    let task = tokio::spawn(async move {
        let api = MenderApi::new(&url, "token", false)?;
        portforward::run(&api, &url, "token", false, "device", "127.0.0.1", &mappings).await
    });
    (ports, task)
}

async fn connect(port: u16) -> TcpStream {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(stream) = TcpStream::connect(("127.0.0.1", port)).await {
                return stream;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the local port is not open")
}

async fn echo(port: u16) -> std::io::Result<()> {
    let mut stream = connect(port).await;
    stream.write_all(b"hello").await?;
    let mut answer = [0_u8; 5];
    timeout(Duration::from_secs(5), stream.read_exact(&mut answer)).await??;
    assert_eq!(&answer, b"hello");
    Ok(())
}

#[tokio::test]
async fn a_refused_connection_does_not_end_the_session() {
    let (ports, task) = forward(&[("tcp", REFUSED), ("tcp", ECHOES)]).await;
    let mut opened = connect(ports[1]).await;
    let mut refused = connect(ports[0]).await;
    let read = timeout(Duration::from_secs(5), refused.read(&mut [0_u8; 8])).await;
    assert!(
        !matches!(read, Err(_) | Ok(Ok(1..))),
        "the refused connection must be closed"
    );

    opened.write_all(b"hello").await.unwrap();
    let mut answer = [0_u8; 5];
    opened.read_exact(&mut answer).await.unwrap();
    echo(ports[1]).await.unwrap();
    task.abort();
}

#[tokio::test]
async fn a_client_that_does_not_read_does_not_block_the_others() {
    let (ports, task) = forward(&[("tcp", FLOODS), ("tcp", ECHOES)]).await;
    let mut slow = connect(ports[0]).await;
    slow.write_all(b"go").await.unwrap();
    // The flood has started, and more than the socket buffers can hold follows.
    slow.read_exact(&mut [0_u8; 1]).await.unwrap();
    echo(ports[1]).await.unwrap();

    let mut rest = vec![0_u8; FLOOD_MESSAGES * FLOOD_SIZE - 1];
    timeout(Duration::from_secs(20), slow.read_exact(&mut rest))
        .await
        .unwrap()
        .unwrap();
    task.abort();
}

#[tokio::test]
async fn the_response_is_received_after_the_client_stops_sending() {
    let (ports, task) = forward(&[("tcp", ECHOES_LATE)]).await;
    let mut stream = connect(ports[0]).await;
    stream.write_all(b"hello").await.unwrap();
    stream.shutdown().await.unwrap();
    let mut answer = [0_u8; 5];
    timeout(Duration::from_secs(5), stream.read_exact(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&answer, b"hello");
    task.abort();
}

#[tokio::test]
async fn each_udp_client_receives_its_own_answers() {
    let (ports, task) = forward(&[("udp", ECHOES_LATE), ("tcp", ECHOES)]).await;
    echo(ports[1]).await.unwrap();
    let one = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let two = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    one.send_to(b"one", ("127.0.0.1", ports[0])).await.unwrap();
    two.send_to(b"two", ("127.0.0.1", ports[0])).await.unwrap();
    for (socket, expected) in [(one, b"one"), (two, b"two")] {
        let mut answer = [0_u8; 16];
        let (read, _) = timeout(Duration::from_secs(5), socket.recv_from(&mut answer))
            .await
            .expect("no answer")
            .unwrap();
        assert_eq!(&answer[..read], expected);
    }
    task.abort();
}

#[tokio::test]
async fn a_lost_session_is_reopened() {
    let (ports, task) = forward(&[("tcp", DROPS_SESSION), ("tcp", ECHOES)]).await;
    echo(ports[1]).await.unwrap();
    let mut dropping = connect(ports[0]).await;
    dropping.write_all(b"x").await.unwrap();
    let _ = timeout(Duration::from_secs(5), dropping.read(&mut [0_u8; 1])).await;

    timeout(Duration::from_secs(15), async {
        while echo(ports[1]).await.is_err() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the session was not reopened");
    assert!(!task.is_finished());
    task.abort();
}

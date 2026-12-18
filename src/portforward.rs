use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    pin::{Pin, pin},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use rmpv::Value;
use serde::Deserialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpListener, TcpStream, UdpSocket,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{Notify, mpsc, watch},
    task::JoinSet,
    time,
};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use crate::{
    api::{MenderApi, is_unauthorized},
    protocol::{
        Accept, DeviceSocket, Open, PROTO_CONTROL, PROTO_PORT_FORWARD, PROTO_PORT_FORWARD_V2,
        PortForwardOpen, ProtoMessage, ProtocolError, connect_device, next_proto, send_proto,
    },
    ui,
};

const CONNECTION_ID: &str = "connection_id";

#[derive(Debug, Deserialize)]
struct PortForwardError {
    #[serde(rename = "err")]
    error: String,
    #[serde(rename = "msgtype", default)]
    message_type: String,
}

impl PortForwardError {
    fn is_stale_connection(&self) -> bool {
        self.error == "unknown connection"
            && matches!(self.message_type.as_str(), "ack" | "forward" | "stop")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortMapping {
    pub protocol: String,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}

impl PortMapping {
    pub fn parse(value: &str) -> Result<Self> {
        let (protocol, value) = value.split_once('/').unwrap_or(("tcp", value));
        if !matches!(protocol, "tcp" | "udp") {
            bail!("unknown protocol `{protocol}`; use tcp or udp");
        }
        let parts: Vec<_> = value.split(':').collect();
        let (local, remote_host, remote) = match parts.as_slice() {
            [port] => (*port, "127.0.0.1", *port),
            [local, remote] => (*local, "127.0.0.1", *remote),
            [local, host, remote] if !host.is_empty() => (*local, *host, *remote),
            _ => bail!("invalid mapping `{value}`"),
        };
        let local_port = parse_port(local)?;
        let remote_port = parse_port(remote)?;
        Ok(Self {
            protocol: protocol.to_owned(),
            local_port,
            remote_host: remote_host.to_owned(),
            remote_port,
        })
    }
}

/// Messages buffered for one local connection. Protocol v2 has no flow control:
/// beyond this backlog, a client that does not read slows the whole session down.
const ROUTE_CAPACITY: usize = 4096;
/// Datagrams kept for a UDP client while the device opens its connection.
const UDP_CAPACITY: usize = 64;
const UDP_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// The protocol cannot signal that a client only stopped sending, so its
/// connection stays open until the device has been silent for this long.
const HALF_CLOSE_GRACE: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// Pings are answered, so a longer silence means that the connection is dead.
const SILENCE_LIMIT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

type Routes = Arc<Mutex<HashMap<String, mpsc::Sender<ProtoMessage>>>>;
/// Connections being opened, oldest first. The device opens them in order.
type Pending = Mutex<VecDeque<String>>;

struct Target<'a> {
    api: &'a MenderApi,
    server: &'a str,
    token: &'a str,
    skip_verify: bool,
    device_id: &'a str,
}

struct Device {
    socket: DeviceSocket,
    protocol: u16,
    session_id: String,
}

enum LocalSocket {
    Tcp(Arc<TcpListener>),
    Udp(Arc<UdpSocket>),
}

enum SessionEnd {
    Shutdown,
    Lost(anyhow::Error),
}

pub async fn run(
    api: &MenderApi,
    server: &str,
    token: &str,
    skip_verify: bool,
    device_id: &str,
    bind_host: &str,
    mapping_values: &[String],
) -> Result<()> {
    let mappings = mapping_values
        .iter()
        .map(|value| PortMapping::parse(value))
        .collect::<Result<Vec<_>>>()?;
    let target = Target {
        api,
        server,
        token,
        skip_verify,
        device_id,
    };
    let mut device = target.connect().await?;
    let device_name = api.display_name(device_id).await;
    ui::device_banner(
        &device_name,
        device_id,
        "Port forwarding — press CTRL+C to stop",
    );
    // Local ports stay open while reconnecting, so new clients simply wait.
    let mut listeners = Vec::new();
    for mapping in mappings {
        let socket = bind(bind_host, &mapping).await?;
        listeners.push((mapping, socket));
    }

    let mut shutdown = pin!(tokio::signal::ctrl_c());
    loop {
        match forward(device, &listeners, shutdown.as_mut()).await {
            SessionEnd::Shutdown => return Ok(()),
            SessionEnd::Lost(error) => ui::warning(format!("{error:#}; reconnecting…")),
        }
        device = tokio::select! {
            device = target.reconnect() => device?,
            _ = &mut shutdown => return Ok(()),
        };
        ui::success("Port forwarding resumed.");
    }
}

impl Target<'_> {
    async fn connect(&self) -> Result<Device> {
        if !self.api.device_connected(self.device_id).await? {
            bail!("device {} is not connected", self.device_id);
        }
        time::timeout(CONNECT_TIMEOUT, self.negotiate())
            .await
            .context("timed out while opening the port-forward session")?
    }

    async fn negotiate(&self) -> Result<Device> {
        let mut socket =
            connect_device(self.server, self.device_id, self.token, self.skip_verify).await?;
        let open = ProtoMessage::new(PROTO_CONTROL, "open")
            .with_body(rmp_serde::to_vec_named(&Open { versions: vec![1] })?);
        send_proto(&mut socket, open).await?;
        let Some(message) = next_proto(&mut socket).await? else {
            bail!("connection closed during port-forward negotiation");
        };
        match message.header.message_type.as_str() {
            "accept" => {}
            "error" => bail!("negotiation rejected: {}", protocol_error(&message.body)),
            _ => bail!("unexpected negotiation response"),
        }
        let accept: Accept = rmp_serde::from_slice(&message.body)?;
        let protocol = [PROTO_PORT_FORWARD_V2, PROTO_PORT_FORWARD]
            .into_iter()
            .find(|protocol| accept.protocols.contains(protocol))
            .context("port forwarding is not enabled on this device")?;
        Ok(Device {
            socket,
            protocol,
            session_id: message.header.session_id,
        })
    }

    /// Retry until the device is back; only a rejected token is final.
    async fn reconnect(&self) -> Result<Device> {
        let mut delay = Duration::from_secs(1);
        loop {
            time::sleep(delay).await;
            match self.connect().await {
                Ok(device) => return Ok(device),
                Err(error) if is_unauthorized(&error) => return Err(error),
                Err(error) => ui::warning(format!("Reconnection failed, retrying: {error:#}")),
            }
            delay = (delay * 2).min(MAX_RECONNECT_DELAY);
        }
    }
}

async fn bind(host: &str, mapping: &PortMapping) -> Result<LocalSocket> {
    let PortMapping {
        protocol,
        local_port,
        remote_host,
        remote_port,
    } = mapping;
    let address = (host, *local_port);
    let socket = if protocol == "udp" {
        UdpSocket::bind(address)
            .await
            .map(|socket| LocalSocket::Udp(Arc::new(socket)))
    } else {
        TcpListener::bind(address)
            .await
            .map(|listener| LocalSocket::Tcp(Arc::new(listener)))
    }
    .with_context(|| format!("failed to listen on {protocol}/{host}:{local_port}"))?;
    println!("Forwarding {protocol}/{host}:{local_port} -> {protocol}/{remote_host}:{remote_port}");
    Ok(socket)
}

/// Serve local clients until the session is lost or `shutdown` completes.
async fn forward<F: Future>(
    device: Device,
    listeners: &[(PortMapping, LocalSocket)],
    shutdown: Pin<&mut F>,
) -> SessionEnd {
    let (mut sink, mut stream) = device.socket.split();
    let (outgoing, mut queue) = mpsc::channel(128);
    let (cancel, cancelled) = watch::channel(false);
    let session = Session {
        protocol: device.protocol,
        id: device.session_id,
        outgoing,
        routes: Routes::default(),
        cancelled,
    };
    let mut acceptors = JoinSet::new();
    for (mapping, socket) in listeners {
        let (mapping, session) = (mapping.clone(), session.clone());
        match socket {
            LocalSocket::Tcp(listener) => {
                acceptors.spawn(serve_tcp(listener.clone(), mapping, session))
            }
            LocalSocket::Udp(socket) => {
                acceptors.spawn(serve_udp(socket.clone(), mapping, session))
            }
        };
    }

    // Sending and receiving progress independently: neither can block the other.
    let pending = Pending::default();
    let end = tokio::select! {
        error = send_queue(&mut sink, &mut queue, &pending) => SessionEnd::Lost(error),
        error = receive(&mut stream, &session, &pending) => SessionEnd::Lost(error),
        _ = shutdown => SessionEnd::Shutdown,
    };
    let _ = cancel.send(true);
    acceptors.shutdown().await;
    if matches!(end, SessionEnd::Shutdown) {
        let _ = time::timeout(Duration::from_secs(2), async {
            send_proto(&mut sink, ProtoMessage::new(PROTO_CONTROL, "close")).await?;
            anyhow::Ok(sink.close().await?)
        })
        .await;
    }
    end
}

async fn send_queue(
    sink: &mut SplitSink<DeviceSocket, Message>,
    queue: &mut mpsc::Receiver<ProtoMessage>,
    pending: &Pending,
) -> anyhow::Error {
    let mut ping = time::interval(PING_INTERVAL);
    loop {
        let sent = tokio::select! {
            Some(message) = queue.recv() => {
                if message.header.message_type == "new"
                    && let Some(connection_id) = message.string_property(CONNECTION_ID)
                {
                    pending.lock().unwrap().push_back(connection_id);
                }
                send_proto(sink, message).await
            }
            _ = ping.tick() => {
                sink.send(Message::Ping(Vec::new().into())).await.map_err(Into::into)
            }
        };
        if let Err(error) = sent {
            return error.context("the port-forward connection was lost");
        }
    }
}

async fn receive(
    stream: &mut SplitStream<DeviceSocket>,
    session: &Session,
    pending: &Pending,
) -> anyhow::Error {
    loop {
        let message = match time::timeout(SILENCE_LIMIT, stream.next()).await {
            Err(_) => return anyhow!("the port-forward connection stopped responding"),
            Ok(None | Some(Ok(Message::Close(_)))) => {
                return anyhow!("the server closed the port-forward connection");
            }
            Ok(Some(Err(error))) => {
                return anyhow::Error::new(error).context("the port-forward connection was lost");
            }
            Ok(Some(Ok(Message::Binary(bytes)))) => match ProtoMessage::decode(&bytes) {
                Ok(message) => message,
                Err(error) => return error.context("invalid message from the device"),
            },
            Ok(Some(Ok(_))) => continue,
        };
        let message_type = message.header.message_type.as_str();
        if message.header.protocol == PROTO_CONTROL {
            match message_type {
                "ping" => {
                    let pong = ProtoMessage::new(PROTO_CONTROL, "pong").with_session(&session.id);
                    let _ = session.outgoing.send(pong).await;
                }
                "close" => return anyhow!("the device closed the port-forward session"),
                _ => {}
            }
        } else if message.header.protocol != session.protocol {
            continue;
        } else if message_type == "error" {
            session.handle_error(&port_forward_error(&message.body), pending);
        } else if let Some(connection_id) = message.string_property(CONNECTION_ID) {
            if message_type == "new" {
                pending.lock().unwrap().retain(|id| *id != connection_id);
            }
            let route = session.routes.lock().unwrap().get(&connection_id).cloned();
            if let Some(route) = route {
                let _ = route.send(message).await;
            }
        }
    }
}

/// What local connections need to exchange messages with the device.
#[derive(Clone)]
struct Session {
    protocol: u16,
    id: String,
    outgoing: mpsc::Sender<ProtoMessage>,
    routes: Routes,
    cancelled: watch::Receiver<bool>,
}

impl Session {
    async fn open(&self, mapping: &PortMapping) -> Result<(String, mpsc::Receiver<ProtoMessage>)> {
        let connection_id = Uuid::new_v4().to_string();
        let body = port_forward_open_body(mapping, &mapping.protocol)?;
        let (route, messages) = mpsc::channel(ROUTE_CAPACITY);
        self.routes
            .lock()
            .unwrap()
            .insert(connection_id.clone(), route);
        self.send(&connection_id, "new", body).await?;
        Ok((connection_id, messages))
    }

    async fn send(&self, connection_id: &str, message_type: &str, body: Vec<u8>) -> Result<()> {
        let message = ProtoMessage::new(self.protocol, message_type)
            .with_session(&self.id)
            .with_property(CONNECTION_ID, Value::from(connection_id))
            .with_body(body);
        Ok(self.outgoing.send(message).await?)
    }

    /// Protocol v1 acknowledges every `forward` message; v2 does not.
    async fn acknowledge(&self, connection_id: &str) -> Result<()> {
        if self.has_acks() {
            self.send(connection_id, "ack", Vec::new()).await?;
        }
        Ok(())
    }

    fn has_acks(&self) -> bool {
        self.protocol == PROTO_PORT_FORWARD
    }

    async fn close(&self, connection_id: &str, notify_remote: bool) {
        self.routes.lock().unwrap().remove(connection_id);
        if notify_remote {
            let _ = self.send(connection_id, "stop", Vec::new()).await;
        }
    }

    /// Errors concern one connection, but the device does not say which one.
    fn handle_error(&self, error: &PortForwardError, pending: &Pending) {
        if error.is_stale_connection() {
            tracing::debug!(
                message_type = %error.message_type,
                "ignoring a late port-forward message for a closed connection"
            );
            return;
        }
        if error.message_type == "new"
            && let Some(connection_id) = pending.lock().unwrap().pop_front()
        {
            // Dropping the route closes the local connection.
            self.routes.lock().unwrap().remove(&connection_id);
        }
        ui::warning(format!(
            "The device reported an error while handling `{}`: {}",
            error.message_type, error.error
        ));
    }

    async fn cancelled(&self) {
        let _ = self
            .cancelled
            .clone()
            .wait_for(|cancelled| *cancelled)
            .await;
    }
}

async fn serve_tcp(listener: Arc<TcpListener>, mapping: PortMapping, session: Session) {
    loop {
        match listener.accept().await {
            Ok((stream, address)) => {
                println!(
                    "Local connection from {address} on port {}",
                    mapping.local_port
                );
                tokio::spawn(handle_connection(
                    stream,
                    mapping.clone(),
                    session.clone(),
                    HALF_CLOSE_GRACE,
                ));
            }
            Err(error) => {
                ui::warning(format!("Failed to accept a local connection: {error}"));
                time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

async fn handle_connection(
    stream: TcpStream,
    mapping: PortMapping,
    session: Session,
    half_close_grace: Duration,
) {
    let Ok((connection_id, messages)) = session.open(&mapping).await else {
        return;
    };
    let (reader, writer) = stream.into_split();
    let ready = Notify::new();
    let (end_of_input, input_ended) = watch::channel(false);
    let notify_remote = tokio::select! {
        () = upload(reader, &session, &connection_id, &ready, &end_of_input) => true,
        notify_remote = download(
            writer, messages, &session, &connection_id, &ready, input_ended, half_close_grace,
        ) => notify_remote,
        () = session.cancelled() => false,
    };
    session.close(&connection_id, notify_remote).await;
}

/// Send local data to the device. Returns when the connection is broken, but
/// not when the client merely stops sending: it may still expect an answer.
async fn upload(
    mut reader: OwnedReadHalf,
    session: &Session,
    connection_id: &str,
    ready: &Notify,
    end_of_input: &watch::Sender<bool>,
) {
    let mut buffer = vec![0_u8; 4096];
    ready.notified().await;
    loop {
        match reader.read(&mut buffer).await {
            Err(_) => return,
            Ok(0) => {
                let _ = end_of_input.send(true);
                return std::future::pending().await;
            }
            Ok(read) => {
                let body = buffer[..read].to_vec();
                if session.send(connection_id, "forward", body).await.is_err() {
                    return;
                }
            }
        }
        if session.has_acks() {
            ready.notified().await;
        }
    }
}

/// Write data from the device to the client. Returns whether the device still
/// has to be told that the connection is closed.
async fn download(
    mut writer: OwnedWriteHalf,
    mut messages: mpsc::Receiver<ProtoMessage>,
    session: &Session,
    connection_id: &str,
    ready: &Notify,
    mut input_ended: watch::Receiver<bool>,
    half_close_grace: Duration,
) -> bool {
    loop {
        let message = tokio::select! {
            biased;
            message = messages.recv() => message,
            () = async {
                let _ = input_ended.wait_for(|ended| *ended).await;
                time::sleep(half_close_grace).await;
            } => return true,
        };
        let Some(message) = message else {
            return false;
        };
        match message.header.message_type.as_str() {
            "new" | "ack" => ready.notify_one(),
            "forward" => {
                if writer.write_all(&message.body).await.is_err() {
                    return true;
                }
                if session.acknowledge(connection_id).await.is_err() {
                    return false;
                }
            }
            "stop" => return false,
            _ => {}
        }
    }
}

/// Give each local UDP client its own connection, so that answers reach the
/// client that sent the request.
async fn serve_udp(socket: Arc<UdpSocket>, mapping: PortMapping, session: Session) {
    let mut clients: HashMap<SocketAddr, mpsc::Sender<Vec<u8>>> = HashMap::new();
    let mut buffer = vec![0_u8; 65_535];
    loop {
        let (read, address) = match socket.recv_from(&mut buffer).await {
            Ok(received) => received,
            // Windows reports here that an earlier answer found no listener.
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => continue,
            Err(error) => {
                ui::warning(format!("Failed to receive a local datagram: {error}"));
                time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        let datagram = buffer[..read].to_vec();
        if let Some(client) = clients.get(&address).filter(|client| !client.is_closed()) {
            // Like any UDP link, drop datagrams that cannot be handled in time.
            let _ = client.try_send(datagram);
            continue;
        }
        clients.retain(|_, client| !client.is_closed());
        let (client, datagrams) = mpsc::channel(UDP_CAPACITY);
        let _ = client.try_send(datagram);
        clients.insert(address, client);
        tokio::spawn(handle_udp_client(
            socket.clone(),
            address,
            datagrams,
            mapping.clone(),
            session.clone(),
        ));
    }
}

async fn handle_udp_client(
    socket: Arc<UdpSocket>,
    address: SocketAddr,
    mut datagrams: mpsc::Receiver<Vec<u8>>,
    mapping: PortMapping,
    session: Session,
) {
    let Ok((connection_id, mut messages)) = session.open(&mapping).await else {
        return;
    };
    let mut ready = false;
    let notify_remote = loop {
        tokio::select! {
            message = messages.recv() => {
                let Some(message) = message else { break false; };
                match message.header.message_type.as_str() {
                    "new" | "ack" => ready = true,
                    "forward" => {
                        let _ = socket.send_to(&message.body, address).await;
                        if session.acknowledge(&connection_id).await.is_err() { break false; }
                    }
                    "stop" => break false,
                    _ => {}
                }
            }
            Some(datagram) = datagrams.recv(), if ready => {
                ready = !session.has_acks();
                if session.send(&connection_id, "forward", datagram).await.is_err() { break false; }
            }
            () = time::sleep(UDP_IDLE_TIMEOUT) => break true,
            () = session.cancelled() => break false,
        }
    };
    session.close(&connection_id, notify_remote).await;
}

fn port_forward_open_body(mapping: &PortMapping, protocol: &str) -> Result<Vec<u8>> {
    Ok(rmp_serde::to_vec_named(&PortForwardOpen {
        remote_host: &mapping.remote_host,
        remote_port: mapping.remote_port,
        protocol,
    })?)
}

fn protocol_error(body: &[u8]) -> String {
    rmp_serde::from_slice::<ProtocolError>(body)
        .map(|error| error.error)
        .unwrap_or_else(|_| String::from_utf8_lossy(body).into_owned())
}

fn port_forward_error(body: &[u8]) -> PortForwardError {
    rmp_serde::from_slice(body).unwrap_or_else(|_| PortForwardError {
        error: String::from_utf8_lossy(body).into_owned(),
        message_type: String::new(),
    })
}

fn parse_port(value: &str) -> Result<u16> {
    let port: u16 = value
        .parse()
        .with_context(|| format!("invalid port `{value}`"))?;
    if port == 0 {
        bail!("the port must be between 1 and 65535");
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde::{Deserialize, Serialize};
    use tokio::{
        io::AsyncWriteExt,
        net::{TcpListener, TcpStream},
        sync::{mpsc, watch},
        task::JoinHandle,
        time::timeout,
    };

    use super::{
        CONNECTION_ID, PortForwardError, PortMapping, Routes, Session, handle_connection,
        port_forward_error, port_forward_open_body,
    };
    use crate::protocol::{PROTO_PORT_FORWARD, PROTO_PORT_FORWARD_V2, ProtoMessage};

    #[derive(Debug, Deserialize, Eq, PartialEq)]
    struct PortForwardOpen {
        remote_host: String,
        remote_port: u16,
        protocol: String,
    }

    #[derive(Serialize)]
    struct EncodedPortForwardError<'a> {
        #[serde(rename = "err")]
        error: &'a str,
        #[serde(rename = "msgtype")]
        message_type: &'a str,
    }

    #[test]
    fn parses_supported_mapping_forms() {
        assert_eq!(
            PortMapping::parse("8000").unwrap(),
            PortMapping {
                protocol: "tcp".into(),
                local_port: 8000,
                remote_host: "127.0.0.1".into(),
                remote_port: 8000
            }
        );
        assert_eq!(
            PortMapping::parse("tcp/8000:192.168.1.10:80").unwrap(),
            PortMapping {
                protocol: "tcp".into(),
                local_port: 8000,
                remote_host: "192.168.1.10".into(),
                remote_port: 80
            }
        );
    }

    #[test]
    fn rejects_invalid_ports() {
        assert!(PortMapping::parse("0:22").is_err());
        assert!(PortMapping::parse("70000:22").is_err());
    }

    #[test]
    fn explicit_remote_host_is_encoded_in_open_request() {
        let mapping = PortMapping::parse("8080:192.168.1.123:4443").unwrap();
        let body = port_forward_open_body(&mapping, "tcp").unwrap();
        let request: PortForwardOpen = rmp_serde::from_slice(&body).unwrap();

        assert_eq!(
            request,
            PortForwardOpen {
                remote_host: "192.168.1.123".into(),
                remote_port: 4443,
                protocol: "tcp".into(),
            }
        );
    }

    struct Connection {
        client: TcpStream,
        route: mpsc::Sender<ProtoMessage>,
        messages: mpsc::Receiver<ProtoMessage>,
        task: JoinHandle<()>,
        _cancel: watch::Sender<bool>,
    }

    /// Open a local connection that the device has accepted.
    async fn open_connection(protocol: u16) -> Connection {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(address), listener.accept());
        let (outgoing, mut messages) = mpsc::channel(4);
        let (cancel, cancelled) = watch::channel(false);
        let routes = Routes::default();
        let session = Session {
            protocol,
            id: "session".into(),
            outgoing,
            routes: routes.clone(),
            cancelled,
        };
        let task = tokio::spawn(handle_connection(
            accepted.unwrap().0,
            PortMapping::parse("8080:192.168.1.123:4443").unwrap(),
            session,
            Duration::from_millis(50),
        ));
        let open = messages.recv().await.unwrap();
        let connection_id = open.string_property(CONNECTION_ID).unwrap();
        let route = routes.lock().unwrap().get(&connection_id).cloned().unwrap();
        route
            .send(ProtoMessage::new(protocol, "new"))
            .await
            .unwrap();
        Connection {
            client: client.unwrap(),
            route,
            messages,
            task,
            _cancel: cancel,
        }
    }

    #[tokio::test]
    async fn remote_tcp_stop_closes_locally_without_echoing_stop() {
        let mut connection = open_connection(PROTO_PORT_FORWARD_V2).await;
        connection
            .route
            .send(ProtoMessage::new(PROTO_PORT_FORWARD_V2, "stop"))
            .await
            .unwrap();
        connection.task.await.unwrap();
        assert!(connection.messages.recv().await.is_none());
    }

    #[tokio::test]
    async fn the_device_is_told_when_the_client_has_left() {
        let mut connection = open_connection(PROTO_PORT_FORWARD_V2).await;
        drop(connection.client);
        let message = timeout(Duration::from_secs(5), connection.messages.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message.header.message_type, "stop");
        assert!(message.string_property(CONNECTION_ID).is_some());
    }

    #[tokio::test]
    async fn protocol_v1_waits_for_each_acknowledgement() {
        let mut connection = open_connection(PROTO_PORT_FORWARD).await;
        // More than one read buffer, so at least two messages are needed.
        connection.client.write_all(&[b'x'; 5000]).await.unwrap();
        let first = connection.messages.recv().await.unwrap();
        assert_eq!(first.header.message_type, "forward");
        let early = timeout(Duration::from_millis(100), connection.messages.recv()).await;
        assert!(early.is_err(), "sent before the acknowledgement");

        connection
            .route
            .send(ProtoMessage::new(PROTO_PORT_FORWARD, "ack"))
            .await
            .unwrap();
        let second = timeout(Duration::from_secs(5), connection.messages.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.header.message_type, "forward");
    }

    #[test]
    fn ignores_only_stale_connection_errors() {
        let encode = |error, message_type| {
            rmp_serde::to_vec_named(&EncodedPortForwardError {
                error,
                message_type,
            })
            .unwrap()
        };

        for message_type in ["ack", "forward", "stop"] {
            assert!(
                port_forward_error(&encode("unknown connection", message_type))
                    .is_stale_connection()
            );
        }
        assert!(!port_forward_error(&encode("unknown connection", "new")).is_stale_connection());
        assert!(!port_forward_error(&encode("connection refused", "new")).is_stale_connection());

        let malformed = port_forward_error(b"plain-text failure");
        assert_eq!(malformed.error, "plain-text failure");
        assert!(malformed.message_type.is_empty());
    }

    #[test]
    fn stale_error_requires_a_message_type() {
        let error = PortForwardError {
            error: "unknown connection".into(),
            message_type: String::new(),
        };
        assert!(!error.is_stale_connection());
    }
}

use crate::protocol::{ERROR, Envelope, HubRejection, REGISTER, REGISTERED, Register, Registered};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use thiserror::Error;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{
        self, Bytes, Message,
        client::IntoClientRequest,
        http::{HeaderValue, header::AUTHORIZATION},
        protocol::WebSocketConfig,
    },
};
use url::Url;

const MAX_MESSAGE: usize = 4 * 1024 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Error)]
pub enum ConnectionError {
    #[error("Enter a ws:// or wss:// Hub URL without embedded credentials.")]
    InvalidUrl,
    #[error("The Hub token is not a valid Authorization header.")]
    InvalidToken,
    #[error("The Hub registration timed out.")]
    Timeout,
    #[error("Unexpected Hub registration message.")]
    InvalidRegistration,
    #[error("Hub rejected registration ({0}): {1}")]
    Rejected(String, String),
    #[error("The Mesh message exceeds the maximum size.")]
    MessageTooLarge,
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    WebSocket(Box<tungstenite::Error>),
}

impl From<tungstenite::Error> for ConnectionError {
    fn from(error: tungstenite::Error) -> Self {
        Self::WebSocket(Box::new(error))
    }
}

#[derive(Debug)]
pub enum Frame {
    Envelope(Envelope),
    Binary(Bytes),
}

pub struct HubConnection {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl HubConnection {
    pub async fn connect(
        endpoint: &str,
        token: Option<&str>,
        registration: &Register,
    ) -> Result<(Self, Registered), ConnectionError> {
        tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            Self::register(endpoint, token, registration),
        )
        .await
        .map_err(|_| ConnectionError::Timeout)?
    }

    async fn register(
        endpoint: &str,
        token: Option<&str>,
        registration: &Register,
    ) -> Result<(Self, Registered), ConnectionError> {
        let (connection, reply) =
            Self::handshake(endpoint, token, Envelope::new(REGISTER, registration)?).await?;
        if reply.kind == REGISTERED {
            return Ok((connection, reply.decode()?));
        }
        Err(ConnectionError::InvalidRegistration)
    }

    pub async fn attach_lane(
        endpoint: &str,
        token: Option<&str>,
        node_name: &str,
        node_id: &str,
        lane: u8,
    ) -> Result<Self, ConnectionError> {
        let hello = Envelope::new(
            "lane_attach",
            &serde_json::json!({"nodeName":node_name,"nodeId":node_id,"lane":lane}),
        )?;
        let (connection, reply) =
            tokio::time::timeout(HANDSHAKE_TIMEOUT, Self::handshake(endpoint, token, hello))
                .await
                .map_err(|_| ConnectionError::Timeout)??;
        if reply.kind == "lane_attached" {
            return Ok(connection);
        }
        Err(ConnectionError::InvalidRegistration)
    }

    async fn handshake(
        endpoint: &str,
        token: Option<&str>,
        hello: Envelope,
    ) -> Result<(Self, Envelope), ConnectionError> {
        let url = Url::parse(endpoint).map_err(|_| ConnectionError::InvalidUrl)?;
        if !matches!(url.scheme(), "ws" | "wss")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(ConnectionError::InvalidUrl);
        }
        let mut request = url.as_str().into_client_request()?;
        if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
            let mut header = HeaderValue::from_str(&format!("Bearer {}", token.trim()))
                .map_err(|_| ConnectionError::InvalidToken)?;
            header.set_sensitive(true);
            request.headers_mut().insert(AUTHORIZATION, header);
        }
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (socket, _) = connect_async_with_config(request, Some(config), false).await?;
        let mut connection = Self { socket };
        connection.send(hello).await?;
        let Some(Frame::Envelope(reply)) = connection.receive().await? else {
            return Err(ConnectionError::InvalidRegistration);
        };
        if reply.kind == ERROR {
            let error: HubRejection = reply.decode()?;
            return Err(ConnectionError::Rejected(error.code, error.message));
        }
        Ok((connection, reply))
    }

    pub async fn send(&mut self, envelope: Envelope) -> Result<(), ConnectionError> {
        let text = serde_json::to_string(&envelope)?;
        if text.len() > MAX_MESSAGE {
            return Err(ConnectionError::MessageTooLarge);
        }
        self.socket.send(Message::Text(text.into())).await?;
        Ok(())
    }

    pub async fn send_binary(&mut self, frame: Bytes) -> Result<(), ConnectionError> {
        if frame.len() > MAX_MESSAGE {
            return Err(ConnectionError::MessageTooLarge);
        }
        self.socket.send(Message::Binary(frame)).await?;
        Ok(())
    }

    pub async fn receive(&mut self) -> Result<Option<Frame>, ConnectionError> {
        while let Some(message) = self.socket.next().await {
            match message? {
                Message::Text(text) => {
                    return Ok(Some(Frame::Envelope(serde_json::from_str(&text)?)));
                }
                Message::Binary(data) => return Ok(Some(Frame::Binary(data))),
                Message::Close(_) => {
                    self.socket.flush().await?;
                    return Ok(None);
                }
                Message::Ping(_) => self.socket.flush().await?,
                _ => {}
            }
        }
        Ok(None)
    }

    pub async fn close(mut self) -> Result<(), ConnectionError> {
        self.socket.close(None).await?;
        Ok(())
    }
}

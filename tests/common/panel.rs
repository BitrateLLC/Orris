#![allow(dead_code)] // every test file uses another part

use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use thorn_idc_protocol::*;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::{WebSocketStream, accept_hdr_async};

pub struct FakePanel {
    pub url: String,
    listener: TcpListener,
}

impl FakePanel {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        Self { url, listener }
    }

    /// Waits for the agent to connect.
    pub async fn accept(&self) -> Connection {
        self.accept_at(WS_PATH).await
    }

    pub async fn accept_at(&self, path: &str) -> Connection {
        let (tcp, _) = timeout(Duration::from_secs(10), self.listener.accept())
            .await
            .expect("the agent connects")
            .unwrap();
        #[allow(clippy::result_large_err)] // the signature is not ours
        let check = |request: &Request, response: Response| {
            assert_eq!(request.uri().path(), path);
            assert_eq!(request.headers()[AGENT_ID_HEADER], "agent-1");
            assert_eq!(request.headers()["authorization"], "Bearer panel-token");
            Ok(response)
        };
        Connection(accept_hdr_async(tcp, check).await.unwrap())
    }
}

pub struct Connection(WebSocketStream<TcpStream>);

impl Connection {
    pub async fn send_raw(&mut self, text: &str) {
        self.0.send(Message::text(text)).await.unwrap();
    }

    pub async fn send_bytes(&mut self, bytes: &'static [u8]) {
        self.0.send(Message::binary(bytes)).await.unwrap();
    }

    /// The next bytes, or nothing once the agent hung up.
    pub async fn bytes(&mut self) -> Option<Vec<u8>> {
        loop {
            let frame = timeout(Duration::from_secs(10), self.0.next()).await;
            match frame.expect("the agent says something")? {
                Ok(Message::Binary(bytes)) => return Some(bytes.to_vec()),
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    pub async fn ask(&mut self, id: &str, vmid: u32, question: Question) {
        let ask = Ask {
            id: id.into(),
            instance: format!("instance-{vmid}"),
            vmid,
            question,
        };
        self.send(PanelMessage::Ask(ask)).await;
    }

    pub async fn answer(&mut self, id: &str) -> Result<Reply, JobError> {
        self.find(|m| match m {
            AgentMessage::Answer { id: i, outcome } if i == id => Some(outcome),
            _ => None,
        })
        .await
    }

    pub async fn send(&mut self, message: PanelMessage) {
        self.send_raw(&serde_json::to_string(&message).unwrap())
            .await;
    }

    pub async fn send_job(&mut self, job: &Job) {
        self.send(PanelMessage::Job(Box::new(job.clone()))).await;
    }

    pub async fn next(&mut self) -> AgentMessage {
        loop {
            let frame = timeout(Duration::from_secs(10), self.0.next())
                .await
                .expect("the agent says something")
                .expect("the agent stays connected")
                .unwrap();
            if let Message::Text(text) = frame {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    pub async fn find<T>(&mut self, mut pick: impl FnMut(AgentMessage) -> Option<T>) -> T {
        let search = async {
            loop {
                if let Some(found) = pick(self.next().await) {
                    return found;
                }
            }
        };
        timeout(Duration::from_secs(10), search)
            .await
            .expect("the message comes")
    }

    pub async fn hello(&mut self) -> Hello {
        match self.next().await {
            AgentMessage::Hello(hello) => hello,
            other => panic!("{other:?}"),
        }
    }

    pub async fn reaches(&mut self, id: &str, step: Step) {
        self.find(|m| match m {
            AgentMessage::JobUpdate { id: i, state } if i == id => {
                matches!(state, JobState::Running { step: s, .. } if s == step).then_some(())
            }
            _ => None,
        })
        .await;
    }

    pub async fn outcome(&mut self, id: &str) -> JobState {
        self.find(|m| match m {
            AgentMessage::JobUpdate { id: i, state } if i == id => {
                (!matches!(state, JobState::Running { .. })).then_some(state)
            }
            _ => None,
        })
        .await
    }

    /// Sends a job, waits for its outcome and acknowledges it.
    pub async fn run(&mut self, job: &Job) -> JobState {
        self.send_job(job).await;
        let state = self.outcome(&job.id).await;
        self.send(PanelMessage::JobAck { id: job.id.clone() }).await;
        state
    }

    pub async fn report_where(&mut self, mut fits: impl FnMut(&Report) -> bool) -> Report {
        self.find(|m| match m {
            AgentMessage::Report(r) if fits(&r) => Some(r),
            _ => None,
        })
        .await
    }
}

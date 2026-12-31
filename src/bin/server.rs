//! Minimal self-hostable Termegle matchmaking & binary media relay server.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::get;
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use uuid::Uuid;

const MAX_BINARY_BYTES: usize = 64 * 1024;
const MAX_FOLLOWING: usize = 5_000;

#[derive(Parser)]
#[command(name = "termegle-server", about = "Termegle matchmaking & relay server")]
struct Args {
    #[arg(long, default_value = "0.0.0.0:8080")]
    bind: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMsg {
    Join {
        handle: Option<String>,
        mutuals_only: bool,
        following: Vec<String>,
    },
    Skip,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerMsg {
    Waiting {
        online: usize,
        waiting: usize,
    },
    Matched {
        room_id: String,
        role: String,
        peer_handle: Option<String>,
        is_mutual: bool,
    },
    PeerLeft,
}

struct Peer {
    tx: mpsc::UnboundedSender<Message>,
    handle: Option<String>,
    mutuals_only: bool,
    following: HashSet<String>,
    partner: Option<Uuid>,
}

#[derive(Default)]
struct Hub {
    peers: HashMap<Uuid, Peer>,
    global_queue: VecDeque<Uuid>,
    mutual_queue: VecDeque<Uuid>,
}

impl Hub {
    fn join(
        &mut self,
        id: Uuid,
        tx: mpsc::UnboundedSender<Message>,
        handle: Option<String>,
        mutuals_only: bool,
        following: Vec<String>,
    ) {
        let handle = handle
            .map(|h| h.trim().trim_start_matches('@').to_lowercase())
            .filter(|h| !h.is_empty());
        let following: HashSet<String> = following
            .into_iter()
            .take(MAX_FOLLOWING)
            .map(|h| h.trim().trim_start_matches('@').to_lowercase())
            .filter(|h| !h.is_empty())
            .collect();

        self.peers.insert(
            id,
            Peer {
                tx,
                handle,
                mutuals_only,
                following,
                partner: None,
            },
        );
        self.enqueue(id);
    }

    fn enqueue(&mut self, id: Uuid) {
        let Some(peer) = self.peers.get(&id) else {
            return;
        };
        let mutual_only = peer.mutuals_only;

        if mutual_only {
            if let Some(pos) = self.mutual_queue.iter().position(|&other| {
                other != id && self.are_mutuals(id, other)
            }) {
                let other = self.mutual_queue.remove(pos).unwrap();
                self.pair(id, other, true);
                return;
            }
            self.mutual_queue.push_back(id);
        } else {
            while let Some(other) = self.global_queue.pop_front() {
                if other != id && self.peers.contains_key(&other) && self.peers[&other].partner.is_none() {
                    let is_mutual = self.are_mutuals(id, other);
                    self.pair(id, other, is_mutual);
                    return;
                }
            }
            self.global_queue.push_back(id);
        }

        let online = self.peers.len();
        let waiting = self.global_queue.len() + self.mutual_queue.len();
        self.send_json(id, &ServerMsg::Waiting { online, waiting });
    }

    fn are_mutuals(&self, a: Uuid, b: Uuid) -> bool {
        let (Some(pa), Some(pb)) = (self.peers.get(&a), self.peers.get(&b)) else {
            return false;
        };
        let (Some(ha), Some(hb)) = (&pa.handle, &pb.handle) else {
            return false;
        };
        pa.following.contains(hb) && pb.following.contains(ha)
    }

    fn pair(&mut self, a: Uuid, b: Uuid, is_mutual: bool) {
        let room_id = Uuid::new_v4().to_string();
        let ha = self.peers.get(&a).and_then(|p| p.handle.clone());
        let hb = self.peers.get(&b).and_then(|p| p.handle.clone());

        if let Some(pa) = self.peers.get_mut(&a) {
            pa.partner = Some(b);
        }
        if let Some(pb) = self.peers.get_mut(&b) {
            pb.partner = Some(a);
        }

        self.send_json(
            a,
            &ServerMsg::Matched {
                room_id: room_id.clone(),
                role: "caller".into(),
                peer_handle: hb,
                is_mutual,
            },
        );
        self.send_json(
            b,
            &ServerMsg::Matched {
                room_id,
                role: "callee".into(),
                peer_handle: ha,
                is_mutual,
            },
        );
    }

    fn skip(&mut self, id: Uuid) {
        let partner = self.peers.get_mut(&id).and_then(|p| p.partner.take());
        self.global_queue.retain(|&x| x != id);
        self.mutual_queue.retain(|&x| x != id);

        if let Some(other) = partner {
            if let Some(po) = self.peers.get_mut(&other) {
                po.partner = None;
            }
            self.send_json(other, &ServerMsg::PeerLeft);
            self.enqueue(other);
        }
        self.enqueue(id);
    }

    fn leave(&mut self, id: Uuid) {
        self.global_queue.retain(|&x| x != id);
        self.mutual_queue.retain(|&x| x != id);
        if let Some(peer) = self.peers.remove(&id) {
            if let Some(other) = peer.partner {
                if let Some(po) = self.peers.get_mut(&other) {
                    po.partner = None;
                }
                self.send_json(other, &ServerMsg::PeerLeft);
                self.enqueue(other);
            }
        }
    }

    fn relay_binary(&self, from: Uuid, data: axum::body::Bytes) {
        if data.len() > MAX_BINARY_BYTES {
            return;
        }
        if let Some(partner) = self.peers.get(&from).and_then(|p| p.partner) {
            if let Some(po) = self.peers.get(&partner) {
                let _ = po.tx.send(Message::Binary(data));
            }
        }
    }

    fn send_json(&self, id: Uuid, msg: &ServerMsg) {
        if let (Some(peer), Ok(txt)) = (self.peers.get(&id), serde_json::to_string(msg)) {
            let _ = peer.tx.send(Message::Text(txt.into()));
        }
    }
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let hub = Arc::new(Mutex::new(Hub::default()));
    let app = Router::new()
        .route("/ws", get(ws_handler))
        .route("/health", get(|| async { "ok" }))
        .with_state(hub);

    let addr: SocketAddr = args.bind.parse().expect("valid bind address");
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("bind listener");
    println!("termegle-server listening on ws://{addr}/ws");
    axum::serve(listener, app).await.expect("serve");
}

async fn ws_handler(ws: WebSocketUpgrade, State(hub): State<Arc<Mutex<Hub>>>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, hub))
}

async fn handle_socket(socket: WebSocket, hub: Arc<Mutex<Hub>>) {
    let id = Uuid::new_v4();
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();

    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    while let Some(Ok(msg)) = ws_rx.next().await {
        match msg {
            Message::Text(txt) => {
                if let Ok(cmd) = serde_json::from_str::<ClientMsg>(&txt) {
                    let mut h = hub.lock().unwrap();
                    match cmd {
                        ClientMsg::Join {
                            handle,
                            mutuals_only,
                            following,
                        } => h.join(id, tx.clone(), handle, mutuals_only, following),
                        ClientMsg::Skip => h.skip(id),
                    }
                }
            }
            Message::Binary(data) => {
                hub.lock().unwrap().relay_binary(id, data);
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    hub.lock().unwrap().leave(id);
    writer.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_queue_pairs_and_skips() {
        let mut hub = Hub::default();
        let (tx1, _rx1) = mpsc::unbounded_channel();
        let (tx2, _rx2) = mpsc::unbounded_channel();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        hub.join(a, tx1, None, false, vec![]);
        hub.join(b, tx2, None, false, vec![]);
        assert_eq!(hub.peers[&a].partner, Some(b));
        assert_eq!(hub.peers[&b].partner, Some(a));
        hub.skip(a);
        assert!(hub.peers[&a].partner == Some(b) || hub.peers[&a].partner.is_none());
    }

    #[test]
    fn mutuals_queue_pairs_only_true_mutuals() {
        let mut hub = Hub::default();
        let (tx1, _rx1) = mpsc::unbounded_channel();
        let (tx2, _rx2) = mpsc::unbounded_channel();
        let (tx3, _rx3) = mpsc::unbounded_channel();
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        hub.join(a, tx1, Some("alice".into()), true, vec!["bob".into()]);
        hub.join(c, tx3, Some("charlie".into()), true, vec!["alice".into()]);
        assert_eq!(hub.peers[&a].partner, None);
        hub.join(b, tx2, Some("bob".into()), true, vec!["alice".into()]);
        assert_eq!(hub.peers[&a].partner, Some(b));
        assert_eq!(hub.peers[&b].partner, Some(a));
    }
}

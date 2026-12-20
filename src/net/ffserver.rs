use tokio::{
    net::{TcpListener, TcpStream},
    sync::{
        mpsc::{self, UnboundedReceiver, UnboundedSender},
        Mutex, RwLock, RwLockMappedWriteGuard, RwLockWriteGuard,
    },
};

use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use crate::{
    error::{log, FFError, FFResult, Severity},
    net::{ClientMetadata, FFConnection, ServerMessage},
};

use super::{ClientType, DisconnectCallback, FFClient, LiveCheckCallback, PacketCallback};

// Readers take a cheap immutable membership snapshot. FFClient keeps its shared
// metadata and sender. Only a concurrent join/leave needs to copy the map.
pub(super) type ClientRegistry = Arc<RwLock<Arc<HashMap<usize, FFClient>>>>;

enum PendingEvent {
    Accept(TcpStream, SocketAddr),
    Disconnect(usize),
}

pub struct FFServer<S: Send + 'static> {
    sock: TcpListener,
    next_client_key: usize,
    pkt_handler: PacketCallback<S>,
    dc_handler: Option<DisconnectCallback<S>>,
    live_check: Option<(Duration, LiveCheckCallback)>,
    clients: ClientRegistry,
    state: Arc<Mutex<S>>,
    event_tx: UnboundedSender<ServerMessage>,
    event_rx: UnboundedReceiver<ServerMessage>,
    pending: Option<PendingEvent>,
}

impl<S: Send + 'static> FFServer<S> {
    pub async fn new(
        addr: SocketAddr,
        pkt_handler: PacketCallback<S>,
        dc_handler: Option<DisconnectCallback<S>>,
        live_check: Option<(Duration, LiveCheckCallback)>,
        state: Arc<Mutex<S>>,
    ) -> FFResult<Self> {
        // Spell out which address failed and why: the bare io::Error keeps the
        // OS detail at debug level, which turns "port already taken" into an
        // unhelpful "I/O error" for whoever is starting the server.
        let sock = TcpListener::bind(addr).await.map_err(|e| {
            let hint = if e.kind() == std::io::ErrorKind::AddrInUse {
                " (is another instance already running?)"
            } else {
                ""
            };
            FFError::build(
                Severity::Fatal,
                format!("Couldn't listen on {}{}: {}", addr, hint, e),
            )
        })?;
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        Ok(Self {
            sock,
            next_client_key: 1,
            pkt_handler,
            dc_handler,
            live_check,
            clients: Arc::new(RwLock::new(Arc::new(HashMap::new()))),
            state,
            event_tx,
            event_rx,
            pending: None,
        })
    }

    pub async fn connect(&mut self, addr: SocketAddr, cltype: ClientType) -> Option<FFClient> {
        let stream = TcpStream::connect(addr).await.ok()?;
        let clients = self.clients.clone();
        let mut clients = clients.write().await;
        let key = self.register_client((stream, addr), Some(cltype), Arc::make_mut(&mut clients));
        clients.get(&key).cloned()
    }

    pub async fn poll(&mut self) -> FFResult<()> {
        // The outer select in the server loop may cancel us at any await. Retain the
        // accepted socket or disconnect until the last lock has been acquired.
        if self.pending.is_none() {
            self.pending = Some(tokio::select! {
                result = self.sock.accept() => {
                    let (socket, addr) = result?;
                    PendingEvent::Accept(socket, addr)
                }
                Some(event) = self.event_rx.recv() => match event {
                    ServerMessage::ClientDisconnected(key) => PendingEvent::Disconnect(key),
                    ServerMessage::Shutdown => return Err(FFError::build(
                        Severity::Fatal,
                        "Shutdown signal received from connection handler; see log for more details".to_string(),
                    )),
                }
            });
        }
        let clients = self.clients.clone();
        let mut clients = clients.write().await;
        let mut state = if matches!(self.pending, Some(PendingEvent::Disconnect(_))) {
            Some(self.state.clone().lock_owned().await)
        } else {
            None
        };
        match self.pending.take().unwrap() {
            PendingEvent::Accept(socket, addr) => {
                log(Severity::Debug, &format!("New connection from {addr}"));
                self.register_client((socket, addr), None, Arc::make_mut(&mut clients));
            }
            PendingEvent::Disconnect(key) => {
                if let Some(client) = clients.get(&key) {
                    if let Some(callback) = self.dc_handler {
                        callback(key, &clients, state.as_deref_mut().unwrap());
                    }
                    log(Severity::Debug, &format!("Client {} disconnected", client.get_addr()));
                    Arc::make_mut(&mut clients).remove(&key);
                }
            }
        }
        Ok(())
    }

    pub fn get_endpoint(&self) -> String {
        self.sock.local_addr().unwrap().to_string()
    }

    pub async fn get_clients(&self) -> Arc<HashMap<usize, FFClient>> {
        self.clients.read().await.clone()
    }

    pub async fn get_clients_mut(&self) -> RwLockMappedWriteGuard<'_, HashMap<usize, FFClient>> {
        RwLockWriteGuard::map(self.clients.write().await, Arc::make_mut)
    }

    fn get_next_client_key(&mut self) -> usize {
        let key = self.next_client_key;
        self.next_client_key += 1;
        key
    }

    fn register_client(
        &mut self,
        conn_data: (TcpStream, SocketAddr),
        client_type: Option<ClientType>,
        clients: &mut HashMap<usize, FFClient>,
    ) -> usize {
        let (sock, addr) = conn_data;
        if let Err(e) = sock.set_nodelay(true) {
            log(
                Severity::Debug,
                &format!("Failed to set TCP_NODELAY for {}: {}", addr, e),
            );
        }

        let meta = ClientMetadata::new(addr, client_type);
        let (client_tx, client_rx) = mpsc::unbounded_channel();
        let client = FFClient::new(client_tx, meta);

        let key: usize = self.get_next_client_key();
        clients.insert(key, client.clone());

        let mut conn = FFConnection::new(
            key,
            sock,
            client,
            self.pkt_handler,
            self.live_check,
            self.clients.clone(),
            self.state.clone(),
        );

        let stx = self.event_tx.clone();
        tokio::spawn(async move {
            conn.run(client_rx, stx).await;
        });

        key
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    #[tokio::test]
    async fn interrupted_disconnect_finishes_exactly_once() {
        let state = Arc::new(Mutex::new(0));
        let mut server = FFServer::new(
            "127.0.0.1:0".parse().unwrap(),
            |_, _, _, _| Box::pin(async { Ok(()) }),
            Some(|key, clients, calls| {
                assert!(clients.contains_key(&key));
                *calls += 1;
            }),
            None,
            state.clone(),
        ).await.unwrap();

        let peer = TcpStream::connect(server.get_endpoint()).await.unwrap();
        server.poll().await.unwrap();
        // An in-flight handler may keep its snapshot during slow database I/O.
        let in_flight = server.get_clients().await;
        let guard = state.lock().await;
        drop(peer);
        // Wait for the real connection task before cancelling at the state lock.
        timeout(Duration::from_secs(2), async {
            while server.event_rx.is_empty() { tokio::task::yield_now().await; }
        }).await.unwrap();
        assert!(futures::poll!(Box::pin(server.poll())).is_pending());
        assert!(matches!(server.pending, Some(PendingEvent::Disconnect(_))));
        drop(guard);
        timeout(Duration::from_secs(2), server.poll()).await.unwrap().unwrap();
        assert_eq!(*state.lock().await, 1);
        assert!(server.get_clients().await.is_empty());
        assert_eq!(in_flight.len(), 1);
        assert!(server.pending.is_none());
    }
}

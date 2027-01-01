//! This module defines [`ConnectionWorker`] which encapsulates the functionality
//! needed to handle one connection within the scope of task.

use {
    super::SendTransactionStats,
    crate::{
        QuicError, WireTransaction,
        logging::{debug, error, trace, warn},
        quic_networking::send_data_over_stream,
        send_transaction_stats::record_error,
    },
    quinn::{ConnectError, Connection, ConnectionError, Endpoint},
    solana_clock::DEFAULT_MS_PER_SLOT,
    solana_leader_schedule::NUM_CONSECUTIVE_LEADER_SLOTS,
    solana_measure::measure::Measure,
    solana_tls_utils::socket_addr_to_quic_server_name,
    std::{
        net::SocketAddr,
        sync::{Arc, atomic::Ordering},
    },
    tokio::{
        sync::mpsc,
        time::{Duration, sleep, timeout},
    },
    tokio_util::sync::CancellationToken,
};

/// The maximum connection handshake timeout for QUIC connections.
/// This is set to 2 seconds, which was the earlier shorter connection idle timeout
/// which was also used by QUINN to timeout connection handshake.
pub(crate) const DEFAULT_MAX_CONNECTION_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);

/// Interval between retry attempts for creating a new connection. This value is
/// a best-effort estimate, based on current network conditions.
const RETRY_SLEEP_INTERVAL: Duration =
    Duration::from_millis(NUM_CONSECUTIVE_LEADER_SLOTS.get() as u64 * DEFAULT_MS_PER_SLOT);

/// [`ConnectionState`] represents the current state of a quic connection.
///
/// It tracks the lifecycle of connection from initial setup to closing phase.
/// The transition function between states is defined in `ConnectionWorker`
/// implementation.
enum ConnectionState {
    NotSetup,
    Active {
        connection: Connection,
        num_reconnects: usize,
    },
    Retry(usize),
    Closing,
}

impl Drop for ConnectionState {
    /// When [`ConnectionState`] is dropped, underlying connection is closed
    /// which means that there is no guarantee that the open streams will
    /// finish.
    fn drop(&mut self) {
        if let Self::Active { connection, .. } = self {
            debug!(
                "Close connection with {:?}, stats: {:?}. All pending streams will be dropped.",
                connection.remote_address(),
                connection.stats()
            );
            connection.close(0u32.into(), b"done");
        }
    }
}

/// [`ConnectionWorker`] holds connection to the validator with address `peer`.
///
/// The worker proactively monitors connection health while processing
/// transactions, detecting connection closures immediately rather than waiting
/// for send failures.
/// If connection has been closed, [`ConnectionWorker`] tries to reconnect
/// `max_reconnect_attempts` times. If connection is in `Active` state, it sends
/// transactions received from `transaction_receiver`. Additionally, it
/// accumulates statistics about connections and streams failures.
pub(crate) struct ConnectionWorker {
    endpoint: Endpoint,
    peer: SocketAddr,
    transaction_receiver: mpsc::Receiver<WireTransaction>,
    connection: ConnectionState,
    last_congestion_events: u64,
    max_reconnect_attempts: usize,
    send_transaction_stats: Arc<SendTransactionStats>,
    handshake_timeout: Duration,
    cancel: CancellationToken,
}

impl ConnectionWorker {
    /// Constructs a [`ConnectionWorker`].
    ///
    /// [`ConnectionWorker`] maintains a connection to a `peer` and processes
    /// transactions from `transaction_receiver`. The `max_reconnect_attempts`
    /// parameter controls how many times the worker will attempt to reconnect
    /// in case of connection failure. The `cancel` token can be used to stop
    /// the worker.
    pub fn new(
        endpoint: Endpoint,
        peer: SocketAddr,
        transaction_receiver: mpsc::Receiver<WireTransaction>,
        max_reconnect_attempts: usize,
        send_transaction_stats: Arc<SendTransactionStats>,
        handshake_timeout: Duration,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            endpoint,
            peer,
            transaction_receiver,
            connection: ConnectionState::NotSetup,
            last_congestion_events: 0,
            max_reconnect_attempts,
            send_transaction_stats,
            handshake_timeout,
            cancel,
        }
    }

    /// Starts the main loop of the [`ConnectionWorker`].
    ///
    /// This method manages the connection to the peer and handles state
    /// transitions. It runs indefinitely until the connection is closed or an
    /// unrecoverable error occurs. The worker monitors both incoming transactions
    /// and connection health simultaneously when in the Active state.
    pub async fn run(&mut self) {
        let cancel = self.cancel.clone();

        let main_loop = async move {
            loop {
                match &self.connection {
                    ConnectionState::Closing => {
                        break;
                    }
                    ConnectionState::NotSetup => {
                        self.create_connection(0).await;
                    }
                    ConnectionState::Active {
                        connection,
                        num_reconnects,
                    } => {
                        let num_reconnects = *num_reconnects;
                        tokio::select! {
                            // Process incoming transactions
                            transaction = self.transaction_receiver.recv() => {
                                match transaction {
                                    Some(transaction) => {
                                        self
                                            .send_transaction(connection.clone(), transaction, num_reconnects)
                                            .await;
                                    }
                                    None => {
                                        debug!(
                                            "Transaction sender has been dropped for peer: {}",
                                            self.peer
                                        );
                                        self.connection = ConnectionState::Closing;
                                        continue;
                                    }
                                }
                            }

                            // Monitor connection health proactively
                            close_reason = connection.closed() => {
                                self.handle_connection_closed(close_reason, num_reconnects);
                                continue;
                            }
                        }
                    }
                    ConnectionState::Retry(num_reconnects) => {
                        if *num_reconnects > self.max_reconnect_attempts {
                            error!(
                                "Failed to establish connection to {}: reached max reconnect \
                                 attempts",
                                self.peer
                            );
                            self.connection = ConnectionState::Closing;
                            continue;
                        }
                        sleep(RETRY_SLEEP_INTERVAL).await;
                        self.reconnect(*num_reconnects).await;
                    }
                }
            }
        };

        tokio::select! {
            () = main_loop => (),
            () = cancel.cancelled() => (),
        }
    }

    /// Handles connection closure events detected by the connection monitor.
    ///
    /// This method logs the close reason with appropriate severity based on
    /// the type of closure, records statistics, and determines whether to
    /// attempt reconnection based on the error type.
    fn handle_connection_closed(&mut self, close_reason: ConnectionError, num_reconnects: usize) {
        match &close_reason {
            ConnectionError::ConnectionClosed(close) => {
                debug!(
                    "Connection to {} closed by peer: code={} reason={:?}",
                    self.peer,
                    close.error_code,
                    String::from_utf8_lossy(&close.reason)
                );
            }
            ConnectionError::ApplicationClosed(close) => {
                debug!(
                    "Connection to {} closed by application: code={} reason={:?}",
                    self.peer,
                    close.error_code,
                    String::from_utf8_lossy(&close.reason)
                );
            }
            ConnectionError::LocallyClosed => {
                debug!("Connection to {} closed locally", self.peer);
            }
            ConnectionError::TimedOut => {
                warn!("Connection to {} timed out", self.peer);
            }
            ConnectionError::Reset => {
                warn!("Connection to {} reset", self.peer);
            }
            ConnectionError::TransportError(e) => {
                warn!(
                    "Connection to {} encountered transport error: {}",
                    self.peer, e
                );
            }
            ConnectionError::VersionMismatch => {
                error!("Connection to {} failed: version mismatch", self.peer);
            }
            ConnectionError::CidsExhausted => {
                warn!(
                    "Connection to {} closed: connection IDs exhausted",
                    self.peer
                );
            }
        }

        record_error(close_reason.clone().into(), &self.send_transaction_stats);

        // Determine next state based on close reason
        // Fatal errors transition to Closing, recoverable errors transition to Retry
        self.connection = match close_reason {
            ConnectionError::VersionMismatch | ConnectionError::LocallyClosed => {
                ConnectionState::Closing
            }
            _ => ConnectionState::Retry(num_reconnects.saturating_add(1)),
        };
    }

    /// Sends a transaction using the provided `connection`.
    ///
    /// In case of error, it doesn't retry to send the same transaction again
    /// but transitions to retry state.
    async fn send_transaction(
        &mut self,
        connection: Connection,
        transaction: WireTransaction,
        num_reconnects: usize,
    ) {
        let mut measure_send = Measure::start("send transaction");
        let result = send_data_over_stream(&connection, transaction).await;

        if let Err(error) = result {
            trace!(
                "Failed to send transaction to {} over stream with error: {error}",
                self.peer
            );
            record_error(error, &self.send_transaction_stats);
            self.connection = ConnectionState::Retry(num_reconnects.saturating_add(1));
            // Exit early since connection is likely broken
            return;
        } else {
            if let ConnectionState::Active {
                num_reconnects: active_reconnects,
                ..
            } = &mut self.connection
            {
                *active_reconnects = 0;
            }
            let events = connection.stats().path.congestion_events;
            self.send_transaction_stats
                .transport_congestion_events
                .fetch_add(
                    events.saturating_sub(self.last_congestion_events),
                    Ordering::Relaxed,
                );
            self.last_congestion_events = events;

            self.send_transaction_stats
                .successfully_sent
                .fetch_add(1, Ordering::Relaxed);
        }
        measure_send.stop();
        debug!(
            "Time to send transaction to {}: {} us",
            self.peer,
            measure_send.as_us()
        );
    }

    /// Attempts to create a new connection to the specified `peer` address.
    ///
    /// If the connection is successful, the state is updated to `Active`.
    ///
    /// If an error occurs, the state may transition to `Retry` or `Closing`,
    /// depending on the nature of the error.
    async fn create_connection(&mut self, retries_attempt: usize) {
        let server_name = socket_addr_to_quic_server_name(self.peer);
        let connecting = self.endpoint.connect(self.peer, &server_name);
        match connecting {
            Ok(connecting) => {
                let mut measure_connection = Measure::start("establish connection");
                let res = timeout(self.handshake_timeout, connecting).await;
                measure_connection.stop();
                debug!(
                    "Establishing connection with {} took: {} us",
                    self.peer,
                    measure_connection.as_us()
                );
                match res {
                    Ok(Ok(connection)) => {
                        self.last_congestion_events = 0;
                        self.connection = ConnectionState::Active {
                            connection,
                            num_reconnects: retries_attempt,
                        };
                    }
                    Ok(Err(err)) => {
                        warn!("Connection error {}: {}", self.peer, err);
                        record_error(err.into(), &self.send_transaction_stats);
                        self.connection = ConnectionState::Retry(retries_attempt.saturating_add(1));
                    }
                    Err(_) => {
                        debug!(
                            "Connection to {} timed out after {:?}",
                            self.peer, self.handshake_timeout
                        );
                        record_error(QuicError::HandshakeTimeout, &self.send_transaction_stats);
                        self.connection = ConnectionState::Retry(retries_attempt.saturating_add(1));
                    }
                }
            }
            Err(connecting_error) => {
                record_error(
                    connecting_error.clone().into(),
                    &self.send_transaction_stats,
                );
                match connecting_error {
                    ConnectError::EndpointStopping => {
                        debug!(
                            "Endpoint stopping, exit connection worker for peer: {}",
                            self.peer
                        );
                        self.connection = ConnectionState::Closing;
                    }
                    ConnectError::InvalidRemoteAddress(_) => {
                        warn!(
                            "Invalid remote address for peer: {}, attempt: {}",
                            self.peer, retries_attempt
                        );
                        self.connection = ConnectionState::Closing;
                    }
                    e => {
                        error!(
                            "Unexpected error has happened while trying to create connection to \
                             {}: {e}",
                            self.peer
                        );
                        self.connection = ConnectionState::Closing;
                    }
                }
            }
        }
    }

    /// Attempts to reconnect to the peer after a connection failure.
    async fn reconnect(&mut self, num_reconnects: usize) {
        debug!(
            "Trying to reconnect to {}. Reopen connection, 0rtt is not implemented yet.",
            self.peer
        );
        // We can reconnect using 0rtt, but not a priority for now. Check if we
        // need to call config.enable_0rtt() on the client side and where
        // session tickets are stored.
        self.create_connection(num_reconnects).await;
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        std::net::{Ipv4Addr, SocketAddrV4},
    };

    fn test_worker(max_reconnect_attempts: usize) -> ConnectionWorker {
        let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let endpoint = Endpoint::client(bind_addr).unwrap();
        let (_tx, rx) = mpsc::channel(1);
        ConnectionWorker::new(
            endpoint,
            bind_addr,
            rx,
            max_reconnect_attempts,
            Arc::new(SendTransactionStats::default()),
            DEFAULT_MAX_CONNECTION_HANDSHAKE_TIMEOUT,
            CancellationToken::new(),
        )
    }

    #[tokio::test]
    async fn handle_connection_closed_increments_reconnect_count() {
        let mut worker = test_worker(2);

        worker.handle_connection_closed(ConnectionError::Reset, 0);
        assert!(matches!(worker.connection, ConnectionState::Retry(1)));

        worker.handle_connection_closed(ConnectionError::Reset, 1);
        assert!(matches!(worker.connection, ConnectionState::Retry(2)));

        worker.handle_connection_closed(ConnectionError::Reset, 2);
        assert!(matches!(worker.connection, ConnectionState::Retry(3)));

        worker.handle_connection_closed(ConnectionError::LocallyClosed, 0);
        assert!(matches!(worker.connection, ConnectionState::Closing));
    }
}

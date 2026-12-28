//! Shared subc loopback-TCP transport primitives.
//!
//! This crate owns the pre-envelope authentication handshake and connection-file
//! discovery format shared by subc-core and client-side shims.

#![forbid(unsafe_code)]

pub mod auth;
pub mod connection_file;
pub mod frame_io;
pub mod local_client;
pub mod service_homes;

pub use auth::{
    authenticate_client, authenticate_client_with_role, authenticate_server, compute_proof,
    AuthError, AuthStage, Authenticated, ClientAuth, ClientHello, ServerProof, CLIENT_AUTH_DOMAIN,
    DEFAULT_CLIENT_ROLE, MAX_AUTH_MESSAGE_LEN, NONCE_LEN, PROOF_LEN, SERVER_PROOF_DOMAIN,
    WATCHDOG_CLIENT_ROLE,
};
pub use connection_file::{
    discover, discovery_candidates, generate_daemon_id, generate_key, read, read_for_client,
    read_for_client_with_local_endpoint, read_with_local_endpoint, user_connection_token,
    write_atomic, write_atomic_with_local_endpoint, ConnectionFileError, ConnectionInfo,
    ConnectionInfoWithLocalEndpoint, Discovered, DiscoveryError, Endpoint, LocalEndpoint,
    TriedCandidate, CONNECTION_FILE_NAME, DAEMON_ID_LEN, KEY_LEN, MIN_KEY_LEN, SCHEMA_VERSION,
};
pub use frame_io::{read_frame, write_frame, FrameIoError, ReadStage};
pub use local_client::{connect_local, LocalStream};
pub use service_homes::ServiceHomes;

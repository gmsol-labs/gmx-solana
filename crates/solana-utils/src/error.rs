use solana_sdk::pubkey::Pubkey;

/// Error type.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Account Not Found.
    #[error("account not found: {0}")]
    AccountNotFound(Pubkey),
    /// Parse url error.
    #[error("parse url: {0}")]
    ParseUrl(#[from] url::ParseError),
    /// Parse cluster error.
    #[error("parse cluster: {0}")]
    ParseCluster(&'static str),
    /// Merge transaction error.
    #[error("merge transaction: {0}")]
    MergeTransaction(&'static str),
    /// Add transaction error.
    #[error("add transaction: {0}")]
    AddTransaction(&'static str),
    /// Compile message error.
    #[error("compile message: {0}")]
    CompileMessage(#[from] solana_sdk::message::CompileError),
    /// Client error.
    #[cfg(feature = "solana-client")]
    #[error("client: {0}")]
    Client(#[from] Box<solana_client::client_error::ClientError>),
    /// Signer error.
    #[error("signer: {0}")]
    Signer(#[from] solana_sdk::signer::SignerError),
    /// Custom error.
    #[error("custom: {0}")]
    Custom(String),
    /// Remaining transactions were not sent after an earlier failure.
    #[error("send aborted after transaction {failed_at} failed")]
    SendAborted {
        /// Index of the transaction whose failure stopped the bundle send.
        failed_at: usize,
    },
    /// The transaction may have been submitted, but its outcome is unknown: the send request
    /// got no valid answer (timeout, dropped connection, bad signature in the response), or
    /// confirmation failed (blockhash expired, RPC error while polling). Look up `signature`
    /// before retrying, or the action may execute twice.
    #[cfg(feature = "solana-client")]
    #[error(
        "transaction {signature} may have been submitted but its outcome is unknown: {source}"
    )]
    SendUnresolved {
        /// Signature of the transaction, computed locally when it was signed.
        signature: solana_sdk::signature::Signature,
        /// Why sending or confirming failed.
        source: Box<solana_client::client_error::ClientError>,
    },
    /// A transaction landed and failed at the requested commitment.
    #[cfg(feature = "solana-client")]
    #[error("transaction {signature} failed on-chain: {source}")]
    TransactionFailed {
        /// Signature of the failed transaction.
        signature: solana_sdk::signature::Signature,
        /// Error reported in the transaction status.
        source: solana_sdk::transaction::TransactionError,
    },
    /// RPC client error.
    #[cfg(feature = "solana-rpc-client-api")]
    #[error("rpc-client-api: {0}")]
    RpcClientApi(Box<solana_rpc_client_api::client_error::Error>),
    /// JSON error.
    #[cfg(feature = "serde_json")]
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// Anchor error.
    #[cfg(feature = "anchor-lang")]
    #[error("anchor: {0}")]
    Anchor(#[from] anchor_lang::error::Error),
    /// Reqwest error.
    #[cfg(feature = "reqwest")]
    #[error("reqwest: {0}")]
    Reqwest(#[from] reqwest::Error),
}

impl<T> From<(T, Error)> for Error {
    fn from(value: (T, crate::Error)) -> Self {
        value.1
    }
}

impl Error {
    /// Create a custom error.
    pub fn custom(msg: impl ToString) -> Self {
        Self::Custom(msg.to_string())
    }

    #[cfg(feature = "solana-client")]
    pub(crate) fn into_legacy_send_error(self) -> Self {
        match self {
            Self::TransactionFailed { source, .. } => Self::Client(Box::new(source.into())),
            other => other,
        }
    }

    /// Signature of a submitted transaction whose outcome is unknown
    /// ([`Error::SendUnresolved`]), or `None` for any other error.
    #[cfg(feature = "solana-client")]
    pub fn unresolved_signature(&self) -> Option<&solana_sdk::signature::Signature> {
        match self {
            Self::SendUnresolved { signature, .. } => Some(signature),
            _ => None,
        }
    }
}

#[cfg(feature = "solana-rpc-client-api")]
impl From<solana_rpc_client_api::client_error::Error> for Error {
    fn from(err: solana_rpc_client_api::client_error::Error) -> Self {
        Self::RpcClientApi(Box::new(err))
    }
}

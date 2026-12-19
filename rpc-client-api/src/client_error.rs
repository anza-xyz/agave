use {
    crate::{request, response},
    solana_transaction_error::TransportError,
    std::io,
    thiserror::Error as ThisError,
};
pub use {
    anyhow::Error as AnyhowError, reqwest, serde_json::error::Error as SerdeJsonError,
    solana_signer::SignerError, solana_transaction_error::TransactionError,
};

#[derive(ThisError, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum ErrorKind {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Reqwest(reqwest::Error),
    #[error("Middleware: {0}")]
    Middleware(AnyhowError),
    #[error(transparent)]
    RpcError(#[from] request::RpcError),
    #[error(transparent)]
    SerdeJson(#[from] SerdeJsonError),
    #[error(transparent)]
    SigningError(#[from] SignerError),
    #[error(transparent)]
    TransactionError(#[from] TransactionError),
    #[error("Custom: {0}")]
    Custom(String),
}

impl ErrorKind {
    pub fn get_transaction_error(&self) -> Option<TransactionError> {
        match self {
            Self::RpcError(request::RpcError::RpcResponseError {
                data:
                    request::RpcResponseErrorData::SendTransactionPreflightFailure(
                        response::RpcSimulateTransactionResult {
                            err: Some(tx_err), ..
                        },
                    ),
                ..
            }) => Some(tx_err.clone().into()),
            Self::TransactionError(tx_err) => Some(tx_err.clone()),
            _ => None,
        }
    }
}

impl From<reqwest::Error> for ErrorKind {
    fn from(mut err: reqwest::Error) -> Self {
        // RPC providers commonly put an API key in the path or query of the
        // endpoint URL, and `reqwest` appends the request URL to its error
        // messages. Keep the scheme, host and port so the error still names
        // the endpoint, and drop the rest.
        if let Some(url) = err.url_mut() {
            url.set_path("");
            url.set_query(None);
            url.set_fragment(None);
            let _ = url.set_username("");
            let _ = url.set_password(None);
        }
        Self::Reqwest(err)
    }
}

impl From<TransportError> for ErrorKind {
    fn from(err: TransportError) -> Self {
        match err {
            TransportError::IoError(err) => Self::Io(err),
            TransportError::TransactionError(err) => Self::TransactionError(err),
            TransportError::Custom(err) => Self::Custom(err),
        }
    }
}

impl From<ErrorKind> for TransportError {
    fn from(client_error_kind: ErrorKind) -> Self {
        match client_error_kind {
            ErrorKind::Io(err) => Self::IoError(err),
            ErrorKind::TransactionError(err) => Self::TransactionError(err),
            ErrorKind::Reqwest(err) => Self::Custom(format!("{err:?}")),
            ErrorKind::RpcError(err) => Self::Custom(format!("{err:?}")),
            ErrorKind::SerdeJson(err) => Self::Custom(format!("{err:?}")),
            ErrorKind::SigningError(err) => Self::Custom(format!("{err:?}")),
            ErrorKind::Custom(err) => Self::Custom(format!("{err:?}")),
            ErrorKind::Middleware(err) => Self::Custom(format!("{err:?}")),
        }
    }
}

#[derive(ThisError, Debug)]
#[error("{kind}")]
pub struct Error {
    pub request: Option<request::RpcRequest>,

    #[source]
    pub kind: Box<ErrorKind>,
}

impl Error {
    pub fn new_with_request(kind: ErrorKind, request: request::RpcRequest) -> Self {
        Self {
            request: Some(request),
            kind: Box::new(kind),
        }
    }

    pub fn into_with_request(self, request: request::RpcRequest) -> Self {
        Self {
            request: Some(request),
            ..self
        }
    }

    pub fn request(&self) -> Option<&request::RpcRequest> {
        self.request.as_ref()
    }

    pub fn kind(&self) -> &ErrorKind {
        self.kind.as_ref()
    }

    pub fn get_transaction_error(&self) -> Option<TransactionError> {
        self.kind.get_transaction_error()
    }
}

impl From<ErrorKind> for Error {
    fn from(kind: ErrorKind) -> Self {
        Self {
            request: None,
            kind: Box::new(kind),
        }
    }
}

impl From<TransportError> for Error {
    fn from(err: TransportError) -> Self {
        Self {
            request: None,
            kind: Box::new(err.into()),
        }
    }
}

impl From<Error> for TransportError {
    fn from(client_error: Error) -> Self {
        (*client_error.kind).into()
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self {
            request: None,
            kind: Box::new(err.into()),
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        Self {
            request: None,
            kind: Box::new(err.into()),
        }
    }
}

impl From<reqwest_middleware::Error> for Error {
    fn from(err: reqwest_middleware::Error) -> Self {
        let kind = match err {
            reqwest_middleware::Error::Middleware(err) => ErrorKind::Middleware(err),
            reqwest_middleware::Error::Reqwest(err) => err.into(),
        };
        Self {
            request: None,
            kind: Box::new(kind),
        }
    }
}

impl From<request::RpcError> for Error {
    fn from(err: request::RpcError) -> Self {
        Self {
            request: None,
            kind: Box::new(err.into()),
        }
    }
}

impl From<serde_json::error::Error> for Error {
    fn from(err: serde_json::error::Error) -> Self {
        Self {
            request: None,
            kind: Box::new(err.into()),
        }
    }
}

impl From<SignerError> for Error {
    fn from(err: SignerError) -> Self {
        Self {
            request: None,
            kind: Box::new(err.into()),
        }
    }
}

impl From<TransactionError> for Error {
    fn from(err: TransactionError) -> Self {
        Self {
            request: None,
            kind: Box::new(err.into()),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

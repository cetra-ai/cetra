use thiserror::Error;

#[derive(Debug, Error)]
pub(crate) enum BenchError {
    #[error("corpus error: {0}")]
    Corpus(String),
    #[error("invalid header '{0}': expected 'Name: Value'")]
    InvalidHeader(String),
    #[error("http client error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid argument: {0}")]
    InvalidArg(String),
}

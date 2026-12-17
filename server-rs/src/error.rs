//! Common error type of the server.
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("too many requests: {0}")]
    TooManyRequests(String),
    #[error("upstream error: {0}")]
    Upstream(String),
    #[error("store error: {0}")]
    Store(String),
    #[error("configuration error: {0}")]
    Config(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub type AppResult<T> = Result<T, AppError>;

/// `error.message` of the Node error: the text without the category prefix that `Display`
/// adds (`store error: ...`). This is what Node stores in a run document or sends in
/// `{ error: error.message }`; `Display` stays for the logs.
pub fn app_error_message(error: &AppError) -> String {
    match error {
        AppError::NotFound(m)
        | AppError::BadRequest(m)
        | AppError::Unauthorized(m)
        | AppError::Forbidden(m)
        | AppError::Conflict(m)
        | AppError::TooManyRequests(m)
        | AppError::Upstream(m)
        | AppError::Store(m)
        | AppError::Config(m) => m.clone(),
        AppError::Other(e) => e.to_string(),
    }
}

/// `error.message || String(error)` of a thrown error: the message, or `"Error"` when it is
/// empty (`String(new Error(''))`). Node records this in the run documents (`truncateError`)
/// and reports it from the admin dispatch.
pub fn thrown_error_text(error: &AppError) -> String {
    let message = app_error_message(error);
    if message.is_empty() { "Error".to_string() } else { message }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_is_the_bare_text_and_an_empty_one_is_error() {
        let store = AppError::Store("quota exceeded".into());
        assert_eq!(store.to_string(), "store error: quota exceeded");
        assert_eq!(app_error_message(&store), "quota exceeded");
        assert_eq!(app_error_message(&AppError::Other(anyhow::anyhow!("boom"))), "boom");
        assert_eq!(app_error_message(&AppError::Upstream(String::new())), "");
        assert_eq!(thrown_error_text(&AppError::Upstream(String::new())), "Error");
        assert_eq!(thrown_error_text(&AppError::Other(anyhow::anyhow!(""))), "Error");
        assert_eq!(thrown_error_text(&store), "quota exceeded");
    }
}

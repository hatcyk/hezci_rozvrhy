//! The data the frontend used to read straight from Firestore (definitions, timetables,
//! aggregates, the time of the last prefetch), served from the store. Mounted at `/api/data`
//! by the caller. The contract is in STORAGE.md ("Read API"); routes/data.js is the Node side.
use crate::state::AppState;
use axum::Router;

pub fn router() -> Router<AppState> {
    Router::new()
}

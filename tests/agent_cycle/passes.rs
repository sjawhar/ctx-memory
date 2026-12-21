//! Maintenance passes: `run_pass` runs a pass over the open records in chunks (`chunking`), up
//! to `CTX_INGEST_WORKERS` chunk sessions at once, hands a pass that reads context each record's
//! context within its bound (`context`), reads the marker after each round (`marker`), gives a
//! chunk the model refused or a model error ended one fresh session, and exits 0 only when every
//! chunk completed (`outcome`). A termination signal stops the chunk sessions still running,
//! through the runner's own session functions (`termination`). The harness and builders they
//! share are in `pass_fixtures`.

mod chunking;
mod context;
mod marker;
mod outcome;
mod termination;

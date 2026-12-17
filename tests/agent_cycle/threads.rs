//! Thread mode: how a round assigns threads and reads worker results (`assignment`), its rounds,
//! cross-thread step and marker (`rounds`), the operator's replay and release (`replay`), and the
//! lifecycle of its sessions: termination, task attempts and session names (`lifecycle`). The
//! harness and builders they share are in `thread_fixtures`.

mod assignment;
mod backlog;
mod earlier_guard;
mod lifecycle;
mod replay;
mod report;
mod review;
mod review_drain;
mod review_gate;
mod review_hardening;
mod review_isolation;
mod review_selection;
mod review_waves;
mod rounds;

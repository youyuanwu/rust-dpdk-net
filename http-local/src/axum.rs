//! Local serving for axum Routers, without axum's `Send` transport requirement.
//!
//! Axum's own handler, state and middleware bounds are unchanged.

use ::axum::Router;

use crate::Serve;

/// Serve an axum Router over backend-supplied incoming connection results.
pub fn serve<'a, I>(incoming: I, router: Router) -> Serve<'a, I, Router> {
    crate::serve(incoming, router)
}

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::extract::Request;
use axum::response::Response;
use tower::{Layer, Service};

use super::impls::AxumRequestState;

/// Tower [`Layer`] that marks every request on the wrapped routes as requiring
/// history encryption.
///
/// # Layer ordering
///
/// This layer must be applied **inside** (i.e., before) [`InertiaMiddleware`] in the
/// middleware stack. In Axum, layers applied later via `.layer()` run earlier on the
/// request path. Therefore, apply `EncryptHistoryLayer` **before** `InertiaMiddleware`:
///
/// ```ignore
/// use axum::Router;
/// use axum::routing::get;
/// use inertia_rust::axum::{InertiaMiddleware, EncryptHistoryLayer};
///
/// Router::new()
///     .route("/secret", get(handler))
///     .layer(EncryptHistoryLayer)        // applied first at request time → needs state
///     .layer(InertiaMiddleware::new(inertia)); // applied second → inserts AxumRequestState
/// ```
///
/// Wait — that means `InertiaMiddleware` is the **outermost** layer (last `.layer()` call)
/// and runs first, inserting `AxumRequestState` before `EncryptHistoryLayer` sees the request.
/// `EncryptHistoryLayer` is the **innermost** layer (first `.layer()` call) and runs second,
/// after state is already in extensions.
///
/// [`InertiaMiddleware`]: super::middleware::InertiaMiddleware
pub struct EncryptHistoryLayer;

impl<S> Layer<S> for EncryptHistoryLayer {
    type Service = EncryptHistoryService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        EncryptHistoryService { inner }
    }
}

pub struct EncryptHistoryService<S> {
    inner: S,
}

impl<S> Service<Request> for EncryptHistoryService<S>
where
    S: Service<Request, Response = Response> + Send + Clone + 'static,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        if let Some(state) = req.extensions().get::<Arc<Mutex<AxumRequestState>>>() {
            state.lock().unwrap().encrypt_history = Some(true);
        } else {
            log::warn!(
                "[Inertia Rust] EncryptHistoryLayer could not find AxumRequestState in request \
                 extensions. Ensure InertiaMiddleware is applied as the outermost layer (last \
                 `.layer()` call) so it runs before EncryptHistoryLayer."
            );
        }

        let fut = self.inner.call(req);
        Box::pin(async move { fut.await })
    }
}

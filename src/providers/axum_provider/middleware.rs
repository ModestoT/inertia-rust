use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use tower::{Layer, Service};

use crate::inertia::Inertia;
use crate::temporary_session::{InertiaSessionToReflash, InertiaTemporarySession};
use crate::{InertiaProp, InertiaProps};

use super::impls::AxumRequestState;

#[derive(Clone)]
pub(crate) struct SharedProps(pub InertiaProps<'static>);

type SharedPropsCallback = Arc<
    dyn Fn(&Request) -> Pin<Box<dyn Future<Output = InertiaProps<'static>> + Send>> + Send + Sync,
>;

/// Tower [`Layer`] that installs per-request Inertia state, injects shared props,
/// and performs the method-override on redirects required by the Inertia.js protocol.
///
/// # Required setup
///
/// Wrap your [`Router`] with this layer, passing an [`Arc<Inertia>`]:
///
/// ```ignore
/// use std::sync::Arc;
/// use axum::Router;
/// use inertia_rust::{Inertia, InertiaConfig, InertiaVersion};
/// use inertia_rust::axum::InertiaMiddleware;
///
/// let inertia = Arc::new(Inertia::new(config).unwrap());
/// let app = Router::new()
///     .route("/", get(handler))
///     .layer(InertiaMiddleware::new(inertia));
/// ```
///
/// [`Router`]: axum::Router
#[derive(Clone)]
pub struct InertiaMiddleware {
    inertia: Arc<Inertia>,
    shared_props_cb: SharedPropsCallback,
}

impl InertiaMiddleware {
    pub fn new(inertia: Arc<Inertia>) -> Self {
        Self {
            inertia,
            shared_props_cb: Arc::new(|_req| Box::pin(async { InertiaProps::default() })),
        }
    }

    pub fn with_shared_props(mut self, cb: SharedPropsCallback) -> Self {
        self.shared_props_cb = cb;
        self
    }
}

impl<S: Clone> Layer<S> for InertiaMiddleware {
    type Service = InertiaMiddlewareService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        InertiaMiddlewareService {
            inner,
            inertia: self.inertia.clone(),
            shared_props_cb: self.shared_props_cb.clone(),
        }
    }
}

#[derive(Clone)]
pub struct InertiaMiddlewareService<S: Clone> {
    inner: S,
    inertia: Arc<Inertia>,
    shared_props_cb: SharedPropsCallback,
}

impl<S> Service<Request> for InertiaMiddlewareService<S>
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

    fn call(&mut self, mut req: Request) -> Self::Future {
        let inertia = self.inertia.clone();
        let cb = self.shared_props_cb.clone();
        let mut inner = self.inner.clone();

        Box::pin(async move {
            // 1. Insert Arc<Inertia> so InertiaFacade::extract_inertia can find it.
            req.extensions_mut().insert(inertia);

            // 2. Create and insert Arc<Mutex<AxumRequestState>> for interior mutability.
            let state: Arc<Mutex<AxumRequestState>> =
                Arc::new(Mutex::new(AxumRequestState::default()));
            req.extensions_mut().insert(state.clone());

            // 3. Stash InertiaTemporarySession in state for reflash support.
            if let Some(session) = req.extensions().get::<InertiaTemporarySession>().cloned() {
                state.lock().unwrap().inertia_session = Some(session);
            }

            // 4. Compute shared props via user callback.
            let mut shared = cb(&req).await;

            // 5. Merge session errors into shared props.
            if let Some(ref session) = state.lock().unwrap().inertia_session.clone() {
                shared.insert("errors", InertiaProp::always(session.errors.clone()));
            }

            // 6. Insert SharedProps into extensions.
            req.extensions_mut().insert(SharedProps(shared));

            let method = req.method().clone();

            // 7. Call inner service.
            let mut res = inner.call(req).await?;

            // 8. Method override: PUT/PATCH/DELETE 301/302 → 303 See Other.
            let status = res.status();
            if [Method::PATCH, Method::PUT, Method::DELETE].contains(&method)
                && (status == StatusCode::MOVED_PERMANENTLY || status == StatusCode::FOUND)
            {
                *res.status_mut() = StatusCode::SEE_OTHER;
            }

            // 9. Session reflash if a version mismatch forced a location redirect.
            let locked = state.lock().unwrap();
            if locked.should_reflash_session {
                if let Some(session) = locked.inertia_session.clone() {
                    res.extensions_mut()
                        .insert(InertiaSessionToReflash(session));
                }
            }

            Ok(res)
        })
    }
}

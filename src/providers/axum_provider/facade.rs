use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::extract::Request;
use axum::response::{Redirect, Response};
use serde_json::Value;

use crate::facade::InertiaFacade;
use crate::inertia::{InertiaResponder, X_INERTIA, X_INERTIA_LOCATION};
use crate::{Component, Inertia, InertiaError, InertiaProps};

use super::impls::AxumRequestState;

#[async_trait(?Send)]
impl InertiaFacade<Request, Response, Redirect> for Inertia {
    #[inline]
    async fn render(req: &Request, component: Component) -> Result<Response, InertiaError> {
        extract_inertia(req)
            .inner_render(req, component, None)
            .await
    }

    #[inline]
    async fn render_with_props(
        req: &Request,
        component: Component,
        props: InertiaProps<'_>,
    ) -> Result<Response, InertiaError> {
        extract_inertia(req)
            .inner_render(req, component, Some(props))
            .await
    }

    #[inline]
    fn location(req: &Request, url: &str) -> Response {
        Inertia::inner_location(req, url)
    }

    #[inline]
    fn encrypt_history(req: &Request, encrypt: bool) {
        Inertia::inner_encrypt_history(req, encrypt);
    }

    #[inline]
    fn clear_history(req: &Request) {
        Inertia::inner_clear_history(req);
    }

    #[inline]
    fn back(req: &Request) -> Redirect {
        extract_inertia(req).inner_back(req)
    }

    #[inline]
    fn back_with_errors<Key: ToString>(req: &Request, errors: HashMap<Key, Value>) -> Redirect {
        extract_inertia(req).inner_back_with_errors(req, errors)
    }

    #[inline]
    fn view_data(req: &Request, data: HashMap<&str, Value>) {
        if let Some(state) = req.extensions().get::<Arc<Mutex<AxumRequestState>>>() {
            let mut locked = state.lock().unwrap();
            for (k, v) in data {
                locked.custom_view_data.insert(k.to_string(), v);
            }
        }
    }
}

fn extract_inertia(req: &Request) -> &Inertia {
    req.extensions()
        .get::<Arc<Inertia>>()
        .map(|arc| arc.as_ref())
        .expect(
            "[Inertia Rust] Arc<Inertia> not found in request extensions. \
             Did you apply InertiaMiddleware to your Router?",
        )
}

/// Returns `true` if the response is an Inertia response (JSON page or redirect).
pub fn is_inertia_response(res: &Response) -> bool {
    let headers = res.headers();

    headers.contains_key(X_INERTIA)
        || headers.contains_key(axum::http::header::LOCATION)
        || headers.contains_key(X_INERTIA_LOCATION)
}

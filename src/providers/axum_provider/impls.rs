use super::{headers, middleware::SharedProps};
use crate::inertia::{Inertia, InertiaHttpRequest, InertiaResponder, ViewData, X_INERTIA};
use crate::props::InertiaProps;
use crate::props::{get_deferred_props, get_mergeable_props, resolve_props};
use crate::req_type::{InertiaRequestType, PartialComponent};
use crate::temporary_session::InertiaTemporarySession;
use crate::utils::request_page_render;
use crate::{Component, InertiaError, InertiaPage, InertiaSSRPage};
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde_json::{json, to_value, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

/// All per-request mutable Inertia state. Stored via `Arc<Mutex<>>` in request extensions
/// so that it can be mutated from `&Request` (via the `InertiaResponder` trait's immutable
/// receiver methods).
#[derive(Default)]
pub(crate) struct AxumRequestState {
    pub clear_history: bool,
    pub encrypt_history: Option<bool>,
    pub session_errors: Option<Map<String, Value>>,
    pub custom_view_data: Map<String, Value>,
    /// Set to `true` when an asset version mismatch forces a location redirect so that
    /// the downstream session middleware knows to reflash `InertiaTemporarySession`.
    pub should_reflash_session: bool,
    /// Cached copy of `InertiaTemporarySession` so it can be reflashed after the response.
    pub inertia_session: Option<InertiaTemporarySession>,
}

/// Contains the errors from this session.
/// May be populated through `Inertia::back_with_errors`. Must be persisted to the session
/// by a user-provided session middleware at the end of the request, so that it is available
/// on the subsequent request.
pub struct SessionErrors(pub Map<String, Value>);

impl IntoResponse for InertiaError {
    fn into_response(self) -> Response {
        Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(self.get_cause()))
            .unwrap()
    }
}

impl IntoResponse for InertiaPage<'_> {
    fn into_response(self) -> Response {
        let json = serde_json::to_string(&self).unwrap();
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json))
            .unwrap()
    }
}

impl InertiaHttpRequest for Request {
    fn is_inertia_request(&self) -> bool {
        self.headers()
            .get(&headers::X_INERTIA)
            .is_some_and(|v| !v.is_empty())
    }

    fn get_request_type(&self) -> Result<InertiaRequestType, InertiaError> {
        let header = match self.headers().get(&headers::X_INERTIA_PARTIAL_COMPONENT) {
            Some(h) => h,
            None => return Ok(InertiaRequestType::Standard),
        };

        let component: Component = header
            .to_str()
            .map_err(|_| {
                InertiaError::SerializationError(format!(
                    "Failed to serialize header {}",
                    headers::X_INERTIA_PARTIAL_COMPONENT
                ))
            })?
            .into();

        let partial_component = PartialComponent {
            component,
            only: extract_partial_header(self, &headers::X_INERTIA_PARTIAL_DATA)?,
            except: extract_partial_header(self, &headers::X_INERTIA_PARTIAL_EXCEPT)?,
        };

        Ok(InertiaRequestType::Partial(partial_component))
    }

    fn check_inertia_version(&self, current_version: &str) -> bool {
        self.headers()
            .get(&headers::X_INERTIA_VERSION)
            .is_none_or(|v| v.to_str().is_ok_and(|s| s == current_version))
    }

    fn get_merge_props_to_be_reset(&self) -> Vec<&str> {
        self.headers()
            .get(&headers::X_INERTIA_RESET)
            .map_or(vec![], |h| h.to_str().unwrap_or("").split(", ").collect())
    }

    fn should_clear_history(&self) -> bool {
        self.extensions()
            .get::<Arc<Mutex<AxumRequestState>>>()
            .is_some_and(|s| s.lock().unwrap().clear_history)
    }

    fn should_encrypt_history(&self, default: bool) -> bool {
        self.extensions()
            .get::<Arc<Mutex<AxumRequestState>>>()
            .and_then(|s| s.lock().unwrap().encrypt_history)
            .unwrap_or(default)
    }
}

fn extract_partial_header(req: &Request, name: &HeaderName) -> Result<Vec<String>, InertiaError> {
    match req.headers().get(name) {
        None => Ok(Vec::new()),
        Some(v) => v
            .to_str()
            .map(|s| s.split(',').map(|p| p.to_string()).collect())
            .map_err(|_| {
                InertiaError::HeaderError(format!(
                    "Header {}'s value must contain only printable ASCII characters.",
                    name
                ))
            }),
    }
}

#[async_trait(?Send)]
impl InertiaResponder<Response, Request, Redirect> for Inertia {
    #[inline]
    async fn inner_render<'b>(
        &'b self,
        req: &'b Request,
        component: Component,
        props: Option<InertiaProps<'b>>,
    ) -> Result<Response, InertiaError> {
        if let Some(forced) = self.check_and_handle_version_mismatch(req) {
            return Ok(forced);
        }

        let props = self.resolve_request_props(props, req);
        let url = req.uri().to_string();
        let req_type: InertiaRequestType = req.get_request_type()?;

        let page = InertiaPage {
            component,
            url: &url,
            version: Some(self.version),
            props: resolve_props(&props, &req_type).await?,
            merge_props: get_mergeable_props(&props, req.get_merge_props_to_be_reset()),
            deferred_props: get_deferred_props(&props, &req_type),
            clear_history: req.should_clear_history(),
            encrypt_history: req.should_encrypt_history(self.encrypt_history),
        };

        let response = if req.is_inertia_request() {
            let json = serde_json::to_string(&page)
                .map_err(|e| InertiaError::SerializationError(e.to_string()))?;
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json))
                .unwrap()
        } else {
            let view_data = self.resolve_view_data(req, page).await;
            let rendered = self.render_page(view_data).await?;
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                .body(Body::from(rendered))
                .unwrap()
        };

        Ok(self.send_response(response))
    }

    #[inline]
    fn inner_location(req: &Request, url: &str) -> Response {
        if !req.is_inertia_request() {
            return Response::builder()
                .status(StatusCode::FOUND)
                .header(header::LOCATION, url)
                .body(Body::empty())
                .unwrap();
        }

        let (name, value) = headers::InertiaHeader::InertiaLocation(url).convert();
        Response::builder()
            .status(StatusCode::CONFLICT)
            .header(name, value)
            .body(Body::empty())
            .unwrap()
    }

    #[inline]
    fn inner_encrypt_history(req: &Request, encrypt: bool) {
        if let Some(state) = req.extensions().get::<Arc<Mutex<AxumRequestState>>>() {
            state.lock().unwrap().encrypt_history = Some(encrypt);
        }
    }

    #[inline]
    fn inner_clear_history(req: &Request) {
        if let Some(state) = req.extensions().get::<Arc<Mutex<AxumRequestState>>>() {
            state.lock().unwrap().clear_history = true;
        }
    }

    #[inline]
    fn inner_back(&self, req: &Request) -> Redirect {
        let uri = req
            .headers()
            .get(header::REFERER)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_owned())
            .or_else(|| {
                req.extensions()
                    .get::<InertiaTemporarySession>()
                    .map(|s| s.prev_req_url.clone())
            })
            .unwrap_or_else(|| "/".to_owned());

        Redirect::to(&uri)
    }

    #[inline]
    fn inner_back_with_errors<Key: ToString>(
        &self,
        req: &Request,
        errors: HashMap<Key, Value>,
    ) -> Redirect {
        if !errors.is_empty() {
            let mut errors_map = Map::new();

            for (key, value) in errors {
                match to_value(value) {
                    Ok(value) => {
                        errors_map.insert(key.to_string(), value);
                    }
                    Err(err) => {
                        log::error!("Failed to serialize session's error value: {}", err);
                        continue;
                    }
                }
            }

            let resolved = resolve_session_errors(errors_map, req);
            if let Some(state) = req.extensions().get::<Arc<Mutex<AxumRequestState>>>() {
                state.lock().unwrap().session_errors = Some(resolved);
            }
        }

        self.inner_back(req)
    }
}

fn resolve_session_errors(errors: Map<String, Value>, req: &Request) -> Map<String, Value> {
    let error_bag_header = match req.headers().get(&headers::X_INERTIA_ERROR_BAG) {
        Some(bag) => bag,
        None => return errors,
    };

    if let Ok(bag) = error_bag_header.to_str() {
        return Map::from_iter([(
            bag.to_string(),
            to_value(errors).unwrap_or_else(|err| {
                log::error!("Failed to serialize session errors: {}", err);
                json!({})
            }),
        )]);
    }

    log::warn!(
        "Received an invalid header {} value. Opting out of error bag.",
        headers::X_INERTIA_ERROR_BAG,
    );

    errors
}

trait InertiaAxumHelpers {
    fn check_and_handle_version_mismatch(&self, req: &Request) -> Option<Response>;
    async fn get_ssr_page(&self, page: &InertiaPage<'_>) -> Option<InertiaSSRPage>;
    fn resolve_custom_view_data(&self, req: &Request, is_ssr: bool) -> Map<String, Value>;
    async fn resolve_view_data<'a>(
        &'a self,
        req: &'a Request,
        page: InertiaPage<'a>,
    ) -> ViewData<'a>;
    async fn render_page(&self, view_data: ViewData<'_>) -> Result<String, InertiaError>;
    fn send_response(&self, response: Response) -> Response;
    fn resolve_request_props<'a>(
        &'a self,
        props: Option<InertiaProps<'a>>,
        req: &Request,
    ) -> InertiaProps<'a>;
}

impl InertiaAxumHelpers for Inertia {
    fn check_and_handle_version_mismatch(&self, req: &Request) -> Option<Response> {
        if req.is_inertia_request() && !req.check_inertia_version(self.version) {
            reflash_inertia_session(req);
            return Some(Inertia::inner_location(req, &req.uri().to_string()));
        }

        None
    }

    async fn get_ssr_page(&self, page: &InertiaPage<'_>) -> Option<InertiaSSRPage> {
        let ssr_server_url = match &self.ssr_url {
            None => return None,
            Some(url) => url,
        };

        request_page_render(ssr_server_url, page)
            .await
            .map(Some)
            .unwrap_or_else(|err| {
                log::debug!("Failed to render page {page:#?}");
                log::error!(
                    "Error on server-side rendering page {}: {err}",
                    page.component.0,
                );
                None
            })
    }

    fn resolve_custom_view_data(&self, req: &Request, is_ssr: bool) -> Map<String, Value> {
        let mut custom_view_data = req
            .extensions()
            .get::<Arc<Mutex<AxumRequestState>>>()
            .map(|s| s.lock().unwrap().custom_view_data.clone())
            .unwrap_or_default();

        custom_view_data.insert("isSsr".into(), is_ssr.into());
        custom_view_data.insert("is_ssr".into(), is_ssr.into());

        custom_view_data
    }

    async fn resolve_view_data<'a>(
        &'a self,
        req: &'a Request,
        page: InertiaPage<'a>,
    ) -> ViewData<'a> {
        let ssr_page = self.get_ssr_page(&page).await;
        let custom_props = self.resolve_custom_view_data(req, ssr_page.is_some());

        ViewData {
            ssr_page,
            custom_props,
            page,
        }
    }

    async fn render_page(&self, view_data: ViewData<'_>) -> Result<String, InertiaError> {
        // `TemplateResolver` uses `async_trait(?Send)` so its future is `!Send`.
        // However, `template_resolver` is bounded `Send + Sync` on `Inertia`, and
        // `ViewData` is `Send`, so the future is safe to send across threads.
        // We wrap it in `AssertSend` to satisfy axum's `Send` requirement.
        struct AssertSend<F>(F);
        unsafe impl<F: Future> Send for AssertSend<F> {}
        impl<F: Future> Future for AssertSend<F> {
            type Output = F::Output;
            fn poll(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Self::Output> {
                // SAFETY: we are projecting through a `Pin<&mut AssertSend<F>>` to `Pin<&mut F>`.
                unsafe { self.map_unchecked_mut(|s| &mut s.0) }.poll(cx)
            }
        }
        AssertSend(self.template_resolver.resolve_template(view_data)).await
    }

    fn send_response(&self, mut response: Response) -> Response {
        let headers = response.headers_mut();

        let (x_inertia, x_inertia_value) = headers::InertiaHeader::Inertia.convert();
        headers.insert(x_inertia, x_inertia_value);
        headers.insert(header::VARY, HeaderValue::from_static(X_INERTIA));

        response
    }

    fn resolve_request_props<'a>(
        &'a self,
        props: Option<InertiaProps<'a>>,
        req: &Request,
    ) -> InertiaProps<'a> {
        let mut props = props.unwrap_or_default();

        if let Some(shared_props) = req.extensions().get::<SharedProps>() {
            props.extend(shared_props.0.clone());
        }

        props
    }
}

fn reflash_inertia_session(req: &Request) {
    if let Some(state) = req.extensions().get::<Arc<Mutex<AxumRequestState>>>() {
        let mut locked = state.lock().unwrap();
        locked.should_reflash_session = true;
        if locked.inertia_session.is_none() {
            locked.inertia_session = req.extensions().get::<InertiaTemporarySession>().cloned();
        }
    }
}

/// A `Send`-safe render method for axum handlers.
///
/// Unlike `InertiaFacade::render_with_props` (which is `!Send` due to `async_trait(?Send)`),
/// this method extracts all data from the request synchronously before any `.await`,
/// allowing the resulting future to be `Send` and compatible with axum's `Handler` trait.
impl Inertia {
    /// A `Send`-safe render method for use in axum handlers.
    ///
    /// Unlike `InertiaFacade::render_with_props` (which produces `!Send` futures due to
    /// `async_trait(?Send)` and `&Request` being `!Send`), this method takes `Request` by value,
    /// extracts all necessary data synchronously, drops the request, then performs async work
    /// with only `Send`-safe owned data. Compatible with axum's `Handler` trait.
    pub async fn render_with_props_send(
        req: Request,
        component: Component,
        props: InertiaProps<'static>,
    ) -> Result<Response, InertiaError> {
        // Synchronous extraction phase — extract everything from req before any .await.
        // req (which is !Sync, hence &req is !Send) is dropped at end of this block.
        let (
            inertia,
            url,
            req_type,
            is_inertia,
            reset_keys,
            clear_history,
            encrypt_history,
            custom_view_data,
            version_mismatch_response,
            merged_props,
        ) = {
            let inertia = req
                .extensions()
                .get::<Arc<Inertia>>()
                .cloned()
                .expect("[Inertia Rust] Arc<Inertia> not found in request extensions. Did you apply InertiaMiddleware?");

            // Version mismatch: build the redirect response synchronously
            let version_mismatch_response =
                if req.is_inertia_request() && !req.check_inertia_version(inertia.version) {
                    reflash_inertia_session(&req);
                    Some(Inertia::inner_location(&req, &req.uri().to_string()))
                } else {
                    None
                };

            let mut merged_props: InertiaProps<'static> = props;
            if let Some(shared) = req.extensions().get::<SharedProps>() {
                merged_props.extend(shared.0.clone());
            }

            let url = req.uri().to_string();
            let req_type = req.get_request_type()?;
            let is_inertia = req.is_inertia_request();
            let reset_keys: Vec<String> = req
                .get_merge_props_to_be_reset()
                .into_iter()
                .map(|s| s.to_owned())
                .collect();
            let clear_history = req.should_clear_history();
            let encrypt_history = req.should_encrypt_history(inertia.encrypt_history);
            let custom_view_data = inertia.resolve_custom_view_data(&req, false);
            // req is dropped here at end of block
            (
                inertia,
                url,
                req_type,
                is_inertia,
                reset_keys,
                clear_history,
                encrypt_history,
                custom_view_data,
                version_mismatch_response,
                merged_props,
            )
        };

        if let Some(resp) = version_mismatch_response {
            return Ok(resp);
        }

        // Async phase — req is gone, all data is Send-safe
        let reset_key_refs: Vec<&str> = reset_keys.iter().map(|s| s.as_str()).collect();
        let merge_props = get_mergeable_props(&merged_props, reset_key_refs);
        let deferred_props = get_deferred_props(&merged_props, &req_type);
        let resolved_props = resolve_props(&merged_props, &req_type).await?;

        let page = InertiaPage {
            component,
            url: &url,
            version: Some(inertia.version),
            props: resolved_props,
            merge_props,
            deferred_props,
            clear_history,
            encrypt_history,
        };

        let response = if is_inertia {
            let json = serde_json::to_string(&page)
                .map_err(|e| InertiaError::SerializationError(e.to_string()))?;
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json))
                .unwrap()
        } else {
            let ssr_page = inertia.get_ssr_page(&page).await;
            let mut cv_data = custom_view_data;
            let is_ssr = ssr_page.is_some();
            cv_data.insert("isSsr".into(), is_ssr.into());
            cv_data.insert("is_ssr".into(), is_ssr.into());
            let view_data = ViewData {
                ssr_page,
                custom_props: cv_data,
                page,
            };
            let rendered = inertia.render_page(view_data).await?;
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                .body(Body::from(rendered))
                .unwrap()
        };

        Ok(inertia.send_response(response))
    }
}

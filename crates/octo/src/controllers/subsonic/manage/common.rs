//! What every Manage action shares: reading the call (mode first, then sign-in, then the live
//! admin check), the person's view of the library, and the answer envelopes. An error carries
//! `octoCode` and, for a missing staged part, `octoPart`, in JSON and in XML.

use std::sync::Arc;

use axum::extract::Request;
use axum::response::Response;
use bytes::Bytes;
use octo_subsonic::subsonic_response_builder::{SUBSONIC_NAMESPACE, SUBSONIC_VERSION};
use octo_subsonic::xml::XElement;
use serde_json::{Map, Value, json};

use crate::app::AppState;
use crate::controllers::subsonic::accounts::{
    OCTO_SUBSONIC_SERVER_VERSION, OCTO_SUBSONIC_TYPE, authenticate_octo_call,
};
use crate::controllers::subsonic::action_helpers::SubsonicCall;
use crate::services::accounts::Principal;
use crate::services::family::kid_filter::is_kid;
use crate::services::family::{FamilyCaller, family_caller};
use crate::services::library_server::query::LibraryScope;
use crate::services::library_server::response::{RenderedReply, WireFormat};
use crate::services::manage::errors::{ManageError, octo_code, words};
use crate::services::manage::selection::{Params, Viewer, read_number};
use crate::services::manage::service::ManageService;
use crate::services::own_library::service::REQUEST_OPEN_WAIT;

/// One Manage request, read and signed in.
pub struct ManageCall {
    pub call: SubsonicCall,
    pub principal: Principal,
    pub username: String,
    /// Read live from the accounts on this request.
    pub admin: bool,
    /// The Family caller, while Family is on.
    pub caller: Option<FamilyCaller>,
    pub service: Arc<ManageService>,
}

impl ManageCall {
    /// Reads the call for any signed-in person. Navidrome mode answers code 0 before any
    /// sign-in is read.
    #[allow(
        clippy::result_large_err,
        reason = "the error is the answer itself, sent at once"
    )]
    pub async fn open(state: &AppState, req: Request) -> Result<ManageCall, Response> {
        let call = SubsonicCall::read(state, req).await?;
        let Some(service) = state.manage.clone() else {
            return Err(manage_err(
                &call,
                &ManageError::new(0, octo_code::NOT_OCTO, words::NOT_OCTO),
            ));
        };
        let principal = authenticate_octo_call(state, &call)
            .await
            .map_err(|refused| *refused)?;
        let Some(username) = principal.username().map(str::to_string) else {
            return Err(manage_err(&call, &ManageError::not_owner()));
        };
        let admin = state.accounts.is_active_admin(&username).await;
        let caller = family_caller(&call.parts.extensions).cloned();
        state.own_library.wait_while_opening(REQUEST_OPEN_WAIT).await;
        Ok(ManageCall {
            call,
            principal,
            username,
            admin,
            caller,
            service,
        })
    }

    /// Reads the call for an admin: anyone else, or an admin disabled or demoted since signing
    /// in, gets code 50 "Only an admin can change the library."
    #[allow(
        clippy::result_large_err,
        reason = "the error is the answer itself, sent at once"
    )]
    pub async fn admin(state: &AppState, req: Request) -> Result<ManageCall, Response> {
        let call = ManageCall::open(state, req).await?;
        if !call.admin {
            return Err(manage_err(&call.call, &ManageError::not_admin()));
        }
        Ok(call)
    }

    /// The person's view: their libraries (narrowed by `musicFolderId`), and the clean-only
    /// rule for a kid.
    pub fn viewer(&self) -> Result<Viewer, ManageError> {
        let folder = read_number(self, "musicFolderId", 1, i64::MAX as u64)?
            .map(|id| i64::try_from(id).unwrap_or(i64::MAX));
        let libs = match LibraryScope::for_principal(&self.principal, folder) {
            LibraryScope::All => None,
            LibraryScope::Only(ids) => Some(ids),
        };
        let clean_only = self.caller.as_ref().is_some_and(is_kid);
        let unrated_is_explicit = self
            .service
            .parts()
            .settings
            .current()
            .family
            .kid_unrated_is_explicit;
        Ok(Viewer::new(
            &self.username,
            self.admin,
            libs,
            clean_only,
            unrated_is_explicit,
        ))
    }

    pub fn ok(&self, key: &str, payload: Value) -> Response {
        manage_ok(&self.call, key, payload)
    }

    pub fn ok_empty(&self) -> Response {
        manage_ok_empty(&self.call)
    }

    pub fn err(&self, error: &ManageError) -> Response {
        manage_err(&self.call, error)
    }
}

impl Params for ManageCall {
    fn one(&self, name: &str) -> Option<String> {
        self.call
            .param(name)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }

    fn many(&self, name: &str) -> Vec<String> {
        let mut values = self.call.incoming.parameter_values(name);
        values.extend(self.call.incoming.parameter_values(&format!("{name}[]")));
        values
            .into_iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect()
    }
}

fn format_of(call: &SubsonicCall) -> WireFormat {
    WireFormat::from_params(call.param("f"), call.param("callback"))
}

fn json_envelope(status: &str) -> Map<String, Value> {
    let mut root = Map::new();
    root.insert("status".into(), status.into());
    root.insert("version".into(), SUBSONIC_VERSION.into());
    root.insert("type".into(), OCTO_SUBSONIC_TYPE.into());
    root.insert("serverVersion".into(), OCTO_SUBSONIC_SERVER_VERSION.into());
    root.insert("openSubsonic".into(), true.into());
    root
}

fn xml_envelope(status: &str) -> XElement {
    XElement::ns(SUBSONIC_NAMESPACE, "subsonic-response")
        .attr("status", status)
        .attr("version", SUBSONIC_VERSION)
        .attr("type", OCTO_SUBSONIC_TYPE)
        .attr("serverVersion", OCTO_SUBSONIC_SERVER_VERSION)
        .attr("openSubsonic", "true")
}

fn finish_json(fmt: &WireFormat, root: Map<String, Value>) -> Response {
    let payload = json!({ "subsonic-response": Value::Object(root) });
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    let reply = match fmt {
        WireFormat::Jsonp(callback) => RenderedReply {
            body: Bytes::from(format!("{callback}({text});")),
            content_type: "application/javascript; charset=utf-8".to_string(),
        },
        _ => RenderedReply {
            body: Bytes::from(text),
            content_type: "application/json; charset=utf-8".to_string(),
        },
    };
    reply.into_response()
}

fn finish_xml(root: &XElement) -> Response {
    RenderedReply {
        body: Bytes::from(root.to_xml_string()),
        content_type: "application/xml; charset=utf-8".to_string(),
    }
    .into_response()
}

/// A JSON payload as XML: scalars become attributes, objects child elements, arrays repeated
/// child elements of the key's name.
pub fn xml_of(name: &str, value: &Value) -> XElement {
    let mut element = XElement::in_namespace(Some(SUBSONIC_NAMESPACE), name);
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                match item {
                    Value::Null => {}
                    Value::Bool(flag) => element.set_attr(key.as_str(), *flag),
                    Value::Number(number) => element.set_attr(key.as_str(), number.to_string()),
                    Value::String(text) => element.set_attr(key.as_str(), text.as_str()),
                    Value::Array(items) => {
                        for entry in items {
                            element.push(xml_of(key, entry));
                        }
                    }
                    Value::Object(_) => element.push(xml_of(key, item)),
                }
            }
        }
        Value::Array(items) => {
            for entry in items {
                element.push(xml_of(name, entry));
            }
        }
        Value::String(text) => element = element.text(text.as_str()),
        Value::Number(number) => element = element.text(number.to_string()),
        Value::Bool(flag) => element = element.text(if *flag { "true" } else { "false" }),
        Value::Null => {}
    }
    element
}

/// An `ok` answer carrying `payload` under `key`.
pub fn manage_ok(call: &SubsonicCall, key: &str, payload: Value) -> Response {
    let fmt = format_of(call);
    match fmt {
        WireFormat::Xml => {
            let mut root = xml_envelope("ok");
            root.push(xml_of(key, &payload));
            finish_xml(&root)
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut root = json_envelope("ok");
            root.insert(key.to_string(), payload);
            finish_json(&fmt, root)
        }
    }
}

/// An `ok` answer with no payload.
pub fn manage_ok_empty(call: &SubsonicCall) -> Response {
    let fmt = format_of(call);
    match fmt {
        WireFormat::Xml => finish_xml(&xml_envelope("ok")),
        WireFormat::Json | WireFormat::Jsonp(_) => finish_json(&fmt, json_envelope("ok")),
    }
}

/// A `failed` answer: `code`, `message`, `octoCode` and, when a staged part is missing,
/// `octoPart`.
pub fn manage_err(call: &SubsonicCall, error: &ManageError) -> Response {
    let fmt = format_of(call);
    match fmt {
        WireFormat::Xml => {
            let mut element = XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "error")
                .attr("code", error.code)
                .attr("message", error.message.as_str());
            if !error.octo_code.is_empty() {
                element.set_attr("octoCode", error.octo_code);
            }
            if let Some(part) = error.octo_part {
                element.set_attr("octoPart", part);
            }
            finish_xml(&xml_envelope("failed").child(element))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut detail = Map::new();
            detail.insert("code".into(), error.code.into());
            detail.insert("message".into(), error.message.clone().into());
            if !error.octo_code.is_empty() {
                detail.insert("octoCode".into(), error.octo_code.into());
            }
            if let Some(part) = error.octo_part {
                detail.insert("octoPart".into(), part.into());
            }
            let mut root = json_envelope("failed");
            root.insert("error".into(), Value::Object(detail));
            finish_json(&fmt, root)
        }
    }
}

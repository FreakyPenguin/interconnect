//! Issue credentials for a separate Matrix device without installing an SDK session.
use crate::recovery::Secret;
use matrix_sdk::{
    Client,
    config::RequestConfig,
    ruma::api::{
        OutgoingRequestExt,
        auth_scheme::SendAccessToken,
        client::{
            session::{get_login_types::v3::LoginType, login::v3, logout},
            uiaa::UserIdentifier,
        },
        error::ErrorKind,
    },
    utils::local_server::LocalServerBuilder,
};
use std::{
    borrow::Cow,
    future::{Future, IntoFuture},
    time::Duration,
};
use zeroize::Zeroizing;

const DEVICE_NAME: &str = "Interconnect API integration";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub enum Auth {
    Password(Zeroizing<String>),
    Browser,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub access_token: Secret,
    pub homeserver: String,
    pub device_id: String,
    pub expires_in: Option<Duration>,
}

pub(crate) async fn request(active: &Client, auth: Auth) -> Result<Token, String> {
    let account = active.user_id().ok_or("Sign in first.")?.to_owned();
    let homeserver = active.homeserver();
    let config = RequestConfig::default()
        .disable_retry()
        .timeout(REQUEST_TIMEOUT);
    // Reuse the transport, while isolating login failures from the connected
    // client's session, SDK store, and unknown-token handling.
    let client = Client::builder()
        .homeserver_url(homeserver.as_str())
        .http_client(active.http_client().raw().clone())
        .request_config(config)
        .build()
        .await
        .map_err(|_| "Could not prepare the integration sign-in.")?;

    let login = match auth {
        Auth::Password(password) => v3::LoginInfo::Password(v3::Password::new(
            UserIdentifier::from(&account),
            password.to_string(),
        )),
        Auth::Browser => tokio::time::timeout(
            Duration::from_secs(180),
            browser_login(
                &client,
                LocalServerBuilder::new()
                    .port_range(8765..8766)
                    .bind_tries(1),
                open_browser,
            ),
        )
        .await
        .map_err(|_| "Browser sign-in timed out.")??,
    };
    let mut request = v3::Request::new(login);
    request.initial_device_display_name = Some(DEVICE_NAME.to_owned());
    let response = client.send(request).await.map_err(|error| {
        match error.client_api_error_kind() {
            Some(ErrorKind::Forbidden) => {
                "The homeserver rejected sign-in. Check your password or try browser sign-in."
            }
            Some(ErrorKind::LimitExceeded(_)) => {
                "The homeserver is rate limiting sign-ins. Wait before trying again."
            }
            _ => "Could not confirm the token request. Refresh Devices before trying again.",
        }
        .to_owned()
    })?;
    let access_token = Secret::new(response.access_token);
    let device_id = response.device_id;
    if active.device_id() == Some(device_id.as_ref()) && response.user_id == account {
        return Err("The homeserver returned your current device. No token was displayed.".into());
    }
    if response.user_id != account {
        let revoked = async {
            let versions = client.supported_versions().await.ok()?;
            let request = logout::v3::Request::new()
                .try_into_http_request::<Vec<u8>>(
                    homeserver.as_str(),
                    SendAccessToken::IfRequired(access_token.expose()),
                    Cow::Owned(versions),
                )
                .ok()?;
            client
                .http_client()
                .send_raw(request.map(Into::into), Some(config))
                .await
                .ok()
        };
        return Err(if tokio::time::timeout(REQUEST_TIMEOUT, revoked).await.ok().flatten().is_some() {
            "Sign-in returned a different account. Sign in as your current Matrix user and try again."
        } else {
            "The homeserver signed in to a different account. Revoke the Interconnect API integration device in that account."
        }.into());
    }
    Ok(Token {
        access_token,
        homeserver: homeserver.to_string(),
        device_id: device_id.to_string(),
        expires_in: response.expires_in,
    })
}

async fn browser_login<F: Future<Output = bool>>(
    client: &Client,
    server: LocalServerBuilder,
    open: impl FnOnce(String) -> F,
) -> Result<v3::LoginInfo, String> {
    let auth = client.matrix_auth();
    let flows = auth
        .get_login_types()
        .await
        .map_err(|_| "Could not check the homeserver's sign-in methods.")?;
    if !flows
        .flows
        .iter()
        .any(|flow| matches!(flow, LoginType::Sso(_)))
    {
        return Err("This homeserver does not offer browser sign-in.".into());
    }
    let (redirect, callback) = server
        .spawn()
        .await
        .map_err(|_| "Could not start the browser sign-in callback.")?;
    let url = auth
        .get_sso_login_url(redirect.as_str(), None)
        .await
        .map_err(|_| "Could not prepare browser sign-in.")?;
    let mut callback = callback.into_future();
    let query = tokio::select! {
        query = &mut callback => query,
        opened = open(url) => {
            if !opened {
                return Err("Could not open your browser.".into());
            }
            callback.await
        }
    }
    .ok_or("The browser did not return a sign-in response.")?;
    let token = url::form_urlencoded::parse(query.as_bytes())
        .find_map(|(key, value)| {
            (key == "loginToken" && !value.is_empty()).then(|| value.into_owned())
        })
        .ok_or("The browser did not return a login token.")?;
    Ok(v3::LoginInfo::Token(v3::Token::new(token)))
}

async fn open_browser(url: String) -> bool {
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(not(target_os = "macos"))]
    let program = "xdg-open";
    tokio::process::Command::new(program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::authentication::matrix::MatrixSession;
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_json, header, header_exists, method, path},
    };

    async fn fixture() -> (MockServer, Client) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/_matrix/client/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.11"]})))
            .mount(&server)
            .await;
        let client = Client::builder()
            .homeserver_url(server.uri())
            .build()
            .await
            .unwrap();
        let session: MatrixSession = serde_json::from_value(json!({
            "user_id": "@alice:example.org",
            "device_id": "DESKTOP",
            "access_token": "desktop-fixture",
        }))
        .unwrap();
        client
            .matrix_auth()
            .restore_session(session, Default::default())
            .await
            .unwrap();
        (server, client)
    }

    async fn mock_password_login(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/login"))
            .and(body_json(json!({
                "type": "m.login.password",
                "identifier": {"type": "m.id.user", "user": "@alice:example.org"},
                "password": "fixture-password",
                "initial_device_display_name": "Interconnect API integration",
            })))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn password_login_issues_a_separate_device_without_using_the_desktop_token() {
        let (server, client) = fixture().await;
        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/login"))
            .and(header_exists("authorization"))
            .respond_with(ResponseTemplate::new(400))
            .expect(0)
            .mount(&server)
            .await;
        mock_password_login(
            &server,
            ResponseTemplate::new(200).set_body_json(json!({
                "user_id": "@alice:example.org",
                "device_id": "INTEGRATION",
                "access_token": "integration-fixture",
                "expires_in_ms": 120_000,
            })),
        )
        .await;
        let token = request(
            &client,
            Auth::Password(Zeroizing::new("fixture-password".into())),
        )
        .await
        .unwrap();
        assert_eq!(token.device_id, "INTEGRATION");
        assert_eq!(token.access_token.expose(), "integration-fixture");
        assert_eq!(token.expires_in, Some(Duration::from_secs(120)));
        assert_eq!(token.homeserver, format!("{}/", server.uri()));
        assert!(!format!("{token:?}").contains("integration-fixture"));
        assert_eq!(client.device_id().unwrap().as_str(), "DESKTOP");
        assert_eq!(client.access_token().as_deref(), Some("desktop-fixture"));
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|request| {
            !request.url.path().ends_with("/sync")
                && request
                    .headers
                    .get("authorization")
                    .is_none_or(|value| value.to_str().unwrap() != "Bearer integration-fixture")
        }));
    }

    #[tokio::test]
    async fn an_unexpected_account_is_revoked_using_only_its_new_token() {
        let (server, client) = fixture().await;
        mock_password_login(
            &server,
            ResponseTemplate::new(200).set_body_json(json!({
                "user_id": "@bob:example.org",
                "device_id": "INTEGRATION",
                "access_token": "other-fixture",
            })),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/logout"))
            .and(header("authorization", "Bearer other-fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let error = request(
            &client,
            Auth::Password(Zeroizing::new("fixture-password".into())),
        )
        .await
        .unwrap_err();
        assert!(error.contains("different account"));
        assert!(!error.contains("other-fixture"));
        assert_eq!(client.access_token().as_deref(), Some("desktop-fixture"));
    }

    #[tokio::test]
    async fn browser_sign_in_receives_and_decodes_the_loopback_login_token() {
        let (server, client) = fixture().await;
        Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/login"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "flows": [{"type": "m.login.sso"}],
            })))
            .expect(1)
            .mount(&server)
            .await;
        let transport = client.http_client().raw().clone();
        let info = browser_login(&client, LocalServerBuilder::new(), |url| async move {
            let url = url::Url::parse(&url).unwrap();
            assert_eq!(url.path(), "/_matrix/client/v3/login/sso/redirect");
            let redirect = url
                .query_pairs()
                .find(|(key, _)| key == "redirectUrl")
                .unwrap()
                .1;
            let mut redirect = url::Url::parse(&redirect).unwrap();
            redirect
                .query_pairs_mut()
                .append_pair("loginToken", "test+token");
            transport
                .get(redirect)
                .send()
                .await
                .unwrap()
                .status()
                .is_success()
        })
        .await
        .unwrap();
        let v3::LoginInfo::Token(token) = info else {
            panic!("expected token login")
        };
        assert_eq!(token.token, "test+token");
    }
}

use super::{App, Message, shell};
use iced::{
    Element, Task,
    widget::{button, column, row, text, text_input},
};
use interconnect::{
    integration_token::{Auth, Token},
    recovery::Secret,
};
use zeroize::Zeroizing;

const PASSWORD_INPUT: &str = "integration-token-password";

pub(super) struct Form {
    serial: u64,
    password: Zeroizing<String>,
    request: Option<iced::task::Handle>,
    result: Option<Result<Token, String>>,
}

#[derive(Clone, Debug)]
pub enum Event {
    Open,
    Password(u64, Secret),
    Submit(u64, Method),
    Finished(u64, Result<Token, String>),
    Copy(u64),
    Close(u64),
}

#[derive(Clone, Copy, Debug)]
pub enum Method {
    Password,
    Browser,
}

fn message(event: Event) -> Message {
    super::message(super::Event::IntegrationToken(event))
}

impl App {
    pub(super) fn integration_token_event(&mut self, event: Event) -> Task<Message> {
        if let Event::Open = event {
            if self.devices.form.is_none()
                && self.devices.integration_token.is_none()
                && self.devices.writes.is_empty()
                && (self.demo.is_some() || self.model.people_directory.is_some())
            {
                self.generation += 1;
                self.devices.integration_token = Some(Form {
                    serial: self.generation,
                    password: Zeroizing::default(),
                    request: None,
                    result: None,
                });
                if self.demo.is_none() {
                    return iced::widget::operation::focus(PASSWORD_INPUT);
                }
            }
            return Task::none();
        }
        let Some(form) = &mut self.devices.integration_token else {
            return Task::none();
        };
        let serial = form.serial;
        match event {
            Event::Password(expected, password) if expected == serial && form.can_submit() => {
                form.password = Zeroizing::new(password.expose().to_owned());
                form.result = None;
            }
            Event::Submit(expected, method) if expected == serial && form.can_submit() => {
                if self.demo.is_some() {
                    form.result = Some(Ok(Token {
                        access_token: Secret::new("demo-only-token".into()),
                        homeserver: "https://example.invalid".into(),
                        device_id: "DEMO-INTEGRATION".into(),
                        expires_in: None,
                    }));
                    return Task::none();
                }
                let Some(directory) = self.model.people_directory.clone() else {
                    return Task::none();
                };
                if matches!(method, Method::Password) && form.password.is_empty() {
                    return Task::none();
                }
                let password = std::mem::take(&mut form.password);
                let auth = match method {
                    Method::Password => Auth::Password(password),
                    Method::Browser => Auth::Browser,
                };
                // Every submission gets a fresh ID, including retries in the same form.
                self.generation += 1;
                let request = self.generation;
                form.serial = request;
                let (task, handle) =
                    Task::perform(directory.request_integration_token(auth), move |result| {
                        message(Event::Finished(request, result))
                    })
                    .abortable();
                form.request = Some(handle.abort_on_drop());
                form.result = None;
                return task;
            }
            Event::Finished(expected, result) if expected == serial && form.request.is_some() => {
                form.request = None;
                form.result = Some(result);
            }
            Event::Copy(expected) if expected == serial => {
                if let Some(Ok(token)) = &form.result {
                    return iced::clipboard::write(token.access_token.expose().to_owned());
                }
            }
            Event::Close(expected) if expected == serial => self.devices.integration_token = None,
            _ => {}
        }
        Task::none()
    }

    pub(super) fn integration_token_view(&self, enabled: bool) -> Element<'_, Message> {
        let Some(form) = &self.devices.integration_token else {
            return button("Request access token…")
                .keyboard_navigation(true)
                .style(shell::quiet_button)
                .on_press_maybe(
                    (enabled && (self.demo.is_some() || self.model.people_directory.is_some()))
                        .then_some(message(Event::Open)),
                )
                .into();
        };
        let serial = form.serial;
        let mut content = column![shell::title("Request access token", 14)].spacing(10);
        if let Some(Ok(token)) = &form.result {
            content = content
                .push(text(format!("Homeserver: {}", token.homeserver)).size(13))
                .push(text(format!("Device ID: {}", token.device_id)).size(13));
            if let Some(lifetime) = token.expires_in {
                content = content.push(
                    text(format!(
                        "Token lifetime at issue: {} seconds",
                        lifetime.as_secs()
                    ))
                    .size(12)
                    .style(shell::muted_text),
                );
            }
            let help = if self.demo.is_some() {
                "This sample token is for the demo."
            } else {
                "Copy the token before closing. Store it privately. To revoke it, refresh Devices and revoke the integration device."
            };
            content = content
                .push(text(help).size(12).style(shell::muted_text))
                .push(
                    button("Copy access token")
                        .keyboard_navigation(true)
                        .on_press_maybe(enabled.then_some(message(Event::Copy(serial)))),
                );
        } else if form.request.is_some() {
            content = content.push(
                text("Waiting for the homeserver. Complete sign-in in your browser if prompted.")
                    .size(13),
            );
        } else {
            content = content.push(
                text("Create a separate Matrix device for a script or integration. The token grants access as your Matrix account.")
                    .size(12)
                    .style(shell::muted_text),
            );
            if let Some(Err(error)) = &form.result {
                content = content.push(text(error).size(12).style(shell::danger_text));
            }
            if self.demo.is_some() {
                content = content.push(
                    button("Generate demo token")
                        .keyboard_navigation(true)
                        .on_press_maybe(
                            enabled.then_some(message(Event::Submit(serial, Method::Password))),
                        ),
                );
            } else {
                let password_submit = enabled && !form.password.is_empty();
                content = content
                    .push(
                        text_input("Matrix password", &form.password)
                            .id(PASSWORD_INPUT)
                            .secure(true)
                            .cursor_blinking(false)
                            .size(13)
                            .padding(8)
                            .on_input_maybe(enabled.then_some(move |value| {
                                message(Event::Password(serial, Secret::new(value)))
                            }))
                            .on_submit_maybe(
                                password_submit
                                    .then_some(message(Event::Submit(serial, Method::Password))),
                            ),
                    )
                    .push(
                        row![
                            button("Sign in with password")
                                .keyboard_navigation(true)
                                .on_press_maybe(
                                    password_submit.then_some(message(Event::Submit(
                                        serial,
                                        Method::Password
                                    )))
                                ),
                            button("Sign in with browser")
                                .keyboard_navigation(true)
                                .style(shell::quiet_button)
                                .on_press_maybe(
                                    enabled
                                        .then_some(message(Event::Submit(serial, Method::Browser)))
                                ),
                        ]
                        .spacing(8),
                    );
            }
        }
        content
            .push(
                button(if matches!(form.result, Some(Ok(_))) {
                    "Done"
                } else {
                    "Cancel"
                })
                .keyboard_navigation(true)
                .style(shell::quiet_button)
                .on_press_maybe(enabled.then_some(message(Event::Close(serial)))),
            )
            .into()
    }
}

impl Form {
    fn can_submit(&self) -> bool {
        self.request.is_none() && !matches!(self.result, Some(Ok(_)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{settings, tests::demo_app};

    #[test]
    fn demo_result_is_local_and_late_results_do_not_reopen_the_form() {
        let mut app = demo_app();
        let _ = app.update(Message::Settings(settings::Event::Open));
        let _ = app.update(Message::Settings(settings::Event::Category(
            settings::Category::Devices,
        )));
        let _ = app.update(message(Event::Open));
        let serial = app.devices.integration_token.as_ref().unwrap().serial;
        let _ = app.update(message(Event::Submit(serial, Method::Password)));
        let Some(Ok(token)) = &app.devices.integration_token.as_ref().unwrap().result else {
            panic!("expected a local demo token");
        };
        let token = token.clone();
        let _ = app.update(Message::Settings(settings::Event::Category(
            settings::Category::Account,
        )));
        assert!(app.devices.integration_token.is_none());
        let _ = app.update(Message::Settings(settings::Event::Category(
            settings::Category::Devices,
        )));
        let _ = app.update(message(Event::Open));
        let _ = app.update(message(Event::Finished(serial, Ok(token))));
        let _ = app.update(message(Event::Close(serial)));
        assert!(
            app.devices
                .integration_token
                .as_ref()
                .unwrap()
                .result
                .is_none()
        );
    }
}

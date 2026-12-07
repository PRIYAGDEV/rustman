//! Rustman — a native Rust HTTP client.
//!
//! The binary is a thin egui shell over the library: it owns the workspace
//! document, renders the panels and forwards requests to the http thread.

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use eframe::egui;
use rustman::http::{spawn_engine, sync_request};
use rustman::model::{
    new_id, ApiKeyLocation, Auth, Collection, EnvVar, Job, Method, Reply, ResponseData,
    SavedRequest, WebViewMode,
};
use rustman::store::Workspace;
use rustman::{curl, highlight, interp, postman};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestTab {
    Headers,
    Body,
    Auth,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarSection {
    Collections,
    History,
    Environment,
    Settings,
}

/// A deferred sidebar mutation, applied after the borrow of the workspace ends.
enum Action {
    NewCollection,
    DeleteCollection(usize),
    AddRequest(usize),
    DeleteRequest(usize, usize),
    SelectRequest(usize, usize),
    ReplayHistory(usize),
}

fn method_color(method: Method) -> egui::Color32 {
    match method {
        Method::Get => egui::Color32::from_rgb(0x2e, 0xa0, 0x43),
        Method::Post => egui::Color32::from_rgb(0x1a, 0x73, 0xe8),
        Method::Put => egui::Color32::from_rgb(0xd9, 0x8a, 0x00),
        Method::Patch => egui::Color32::from_rgb(0x9b, 0x51, 0xe0),
        Method::Delete => egui::Color32::from_rgb(0xd9, 0x30, 0x25),
    }
}

fn status_color(status: u16) -> egui::Color32 {
    if status < 300 {
        egui::Color32::from_rgb(0x2e, 0xa0, 0x43)
    } else if status < 400 {
        egui::Color32::from_rgb(0x1a, 0x73, 0xe8)
    } else if status < 500 {
        egui::Color32::from_rgb(0xd9, 0x8a, 0x00)
    } else {
        egui::Color32::from_rgb(0xd9, 0x30, 0x25)
    }
}

/// Splits "Key: Value" lines into header pairs, ignoring blanks and comments.
fn parse_header_lines(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (key, value) = line.split_once(':')?;
            Some((key.trim().to_string(), value.trim().to_string()))
        })
        .collect()
}

/// Renders headers back into the "Key: Value" text the editor uses.
fn headers_to_text(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .map(|(key, value)| format!("{key}: {value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Builds the job that will be sent. Every editable field is interpolated
/// against the active environment first, so the engine only ever sees concrete
/// values. Returns `None` when the URL resolves to nothing.
fn build_job(
    method: Method,
    url: &str,
    headers_text: &str,
    body: &str,
    auth: &Auth,
    vars: &HashMap<String, String>,
    proxy_url: Option<String>,
) -> Option<Job> {
    let url = interp::interpolate(url.trim(), vars);
    if url.is_empty() {
        return None;
    }

    let headers = parse_header_lines(headers_text)
        .into_iter()
        .map(|(key, value)| {
            (
                interp::interpolate(&key, vars),
                interp::interpolate(&value, vars),
            )
        })
        .collect();

    let body = if body.trim().is_empty() {
        None
    } else {
        Some(interp::interpolate(body, vars))
    };

    let auth = match auth {
        Auth::None => Auth::None,
        Auth::Bearer { token } => Auth::Bearer {
            token: interp::interpolate(token, vars),
        },
        Auth::Basic { username, password } => Auth::Basic {
            username: interp::interpolate(username, vars),
            password: interp::interpolate(password, vars),
        },
        Auth::ApiKey {
            key,
            value,
            location,
        } => Auth::ApiKey {
            key: interp::interpolate(key, vars),
            value: interp::interpolate(value, vars),
            location: *location,
        },
    };

    Some(Job {
        method,
        url,
        headers,
        body,
        auth,
        proxy_url,
    })
}

/// Names written as `{{name}}` that the environment does not define, so a typo
/// is reported instead of being sent literally.
fn unresolved_vars(job: &Job, vars: &HashMap<String, String>) -> Vec<String> {
    let mut missing: Vec<String> = Vec::new();
    let mut scan = |text: &str| {
        let mut rest = text;
        while let Some(start) = rest.find("{{") {
            let after = &rest[start + 2..];
            let Some(end) = after.find("}}") else { return };
            let name = after[..end].trim();
            if !name.is_empty() && !vars.contains_key(name) && !missing.iter().any(|s| s == name) {
                missing.push(name.to_string());
            }
            rest = &after[end + 2..];
        }
    };

    scan(&job.url);
    for (key, value) in &job.headers {
        scan(key);
        scan(value);
    }
    if let Some(body) = &job.body {
        scan(body);
    }
    match &job.auth {
        Auth::None => {}
        Auth::Bearer { token } => scan(token),
        Auth::Basic { username, password } => {
            scan(username);
            scan(password);
        }
        Auth::ApiKey { key, value, .. } => {
            scan(key);
            scan(value);
        }
    }

    missing.sort();
    missing
}

/// Pretty-prints a JSON body, leaving anything else untouched.
fn pretty_body(body: &str, content_type: Option<&str>) -> String {
    let looks_json = content_type
        .map(|value| value.to_ascii_lowercase().contains("json"))
        .unwrap_or(false)
        || body.trim_start().starts_with('{')
        || body.trim_start().starts_with('[');

    if looks_json {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
            if let Ok(pretty) = serde_json::to_string_pretty(&value) {
                return pretty;
            }
        }
    }

    body.to_string()
}

/// The editor state a sidebar selection loads into the main pane.
struct LoadedRequest {
    method: Method,
    url: String,
    headers_text: String,
    body: String,
    auth: Auth,
}

/// Maps one saved request onto the editor fields, so the click handler stays a
/// thin assignment and the mapping itself is testable without a UI.
fn load_request(request: &SavedRequest) -> LoadedRequest {
    LoadedRequest {
        method: request.method,
        url: request.url.clone(),
        headers_text: headers_to_text(&request.headers),
        body: request.body.clone(),
        auth: request.auth.clone(),
    }
}

/// Keeps the sidebar selection pointing at the same item after a collection is
/// removed, so deleting one collection does not silently deselect another.
fn selection_after_collection_removed(
    selected: Option<(usize, usize)>,
    removed: usize,
) -> Option<(usize, usize)> {
    match selected {
        Some((collection, _request)) if collection == removed => None,
        Some((collection, request)) if collection > removed => Some((collection - 1, request)),
        other => other,
    }
}

/// Same idea for a removed request inside one collection.
fn selection_after_request_removed(
    selected: Option<(usize, usize)>,
    collection: usize,
    removed: usize,
) -> Option<(usize, usize)> {
    match selected {
        Some((index, request)) if index == collection && request == removed => None,
        Some((index, request)) if index == collection && request > removed => {
            Some((index, request - 1))
        }
        other => other,
    }
}

struct Rustman {
    workspace: Workspace,
    interpolated_vars: HashMap<String, String>,

    method: Method,
    url: String,
    headers_text: String,
    body: String,
    auth: Auth,

    tab: RequestTab,
    section: SidebarSection,
    selected: Option<(usize, usize)>,
    new_collection: String,
    import_path: String,
    notice: Option<String>,
    curl_modal_open: bool,
    curl_input: String,
    curl_error: Option<String>,
    curl_pending_save: Option<SavedRequest>,

    job_tx: UnboundedSender<Job>,
    reply_rx: Receiver<Reply>,
    response: Option<ResponseData>,
    error: Option<String>,
    in_flight: bool,
    last_sent: Option<(Method, String)>,
    dirty: bool,
}

impl Rustman {
    fn new(job_tx: UnboundedSender<Job>, reply_rx: Receiver<Reply>) -> Self {
        Self {
            workspace: Workspace::load(),
            interpolated_vars: HashMap::new(),
            method: Method::Get,
            url: "https://httpbin.org/get".to_string(),
            headers_text: String::new(),
            body: String::new(),
            auth: Auth::None,
            tab: RequestTab::Headers,
            section: SidebarSection::Collections,
            selected: None,
            new_collection: String::new(),
            import_path: String::new(),
            notice: None,
            curl_modal_open: false,
            curl_input: String::new(),
            curl_error: Option::None,
            curl_pending_save: None,
            job_tx,
            reply_rx,
            response: None,
            error: None,
            in_flight: false,
            last_sent: None,
            dirty: false,
        }
    }

    fn persist(&mut self) {
        if let Err(err) = self.workspace.save() {
            self.notice = Some(format!("could not save workspace: {err}"));
        }
    }

    fn send(&mut self) {
        let proxy_url = if self.workspace.settings.server.enabled {
            let trimmed = self.workspace.settings.server.proxy_url.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        } else {
            None
        };

        let Some(job) = build_job(
            self.method,
            &self.url,
            &self.headers_text,
            &self.body,
            &self.auth,
            &self.interpolated_vars,
            proxy_url,
        ) else {
            return;
        };

        let missing = unresolved_vars(&job, &self.interpolated_vars);
        self.notice = if missing.is_empty() {
            None
        } else {
            Some(format!("unresolved variable(s): {}", missing.join(", ")))
        };

        let last_sent = (job.method, job.url.clone());
        match self.job_tx.send(job) {
            Ok(()) => {
                self.in_flight = true;
                self.error = None;
                self.last_sent = Some(last_sent);
            }
            Err(_) => self.error = Some("the http engine is no longer running".to_string()),
        }
    }

    /// Writes the editor state back into the request currently selected in the
    /// sidebar, so loading a request is not one-way.
    fn save_selected(&mut self) {
        let Some((collection_index, request_index)) = self.selected else {
            self.notice = Some("select a request in the sidebar first".to_string());
            return;
        };

        let headers = parse_header_lines(&self.headers_text);
        let Some(request) = self
            .workspace
            .collections
            .get_mut(collection_index)
            .and_then(|collection| collection.requests.get_mut(request_index))
        else {
            self.notice = Some("that request no longer exists".to_string());
            return;
        };

        request.method = self.method;
        request.url = self.url.clone();
        request.headers = headers;
        request.body = self.body.clone();
        request.auth = self.auth.clone();

        self.dirty = true;
        self.notice = Some("saved".to_string());
    }

    fn drain_replies(&mut self) {
        while let Ok(reply) = self.reply_rx.try_recv() {
            self.in_flight = false;
            match reply.result {
                Ok(data) => {
                    if let Some((method, url)) = self.last_sent.clone() {
                        self.workspace.record(method, url, Some(data.status));
                        self.dirty = true;
                    }
                    self.response = Some(data);
                    self.error = None;
                }
                Err(err) => {
                    if let Some((method, url)) = self.last_sent.clone() {
                        self.workspace.record(method, url, None);
                        self.dirty = true;
                    }
                    self.response = None;
                    self.error = Some(err);
                }
            }
        }
    }

    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(4.0);

                egui::ComboBox::from_id_salt("method_dropdown")
                    .selected_text(
                        egui::RichText::new(self.method.as_str())
                            .color(method_color(self.method))
                            .strong(),
                    )
                    .width(88.0)
                    .show_ui(ui, |ui| {
                        for method in Method::ALL {
                            ui.selectable_value(
                                &mut self.method,
                                method,
                                egui::RichText::new(method.as_str()).color(method_color(method)),
                            );
                        }
                    });

                let url_edit = ui.add(
                    egui::TextEdit::singleline(&mut self.url)
                        .hint_text("https://httpbin.org/get")
                        .desired_width((ui.available_width() - 108.0).max(120.0))
                        .font(egui::TextStyle::Monospace),
                );

                let submitted =
                    url_edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                let can_send = !self.in_flight && !self.url.trim().is_empty();
                let label = if self.in_flight { "Sending…" } else { "Send" };
                let clicked = ui
                    .add_enabled(can_send, egui::Button::new(label))
                    .clicked();

                if (clicked || submitted) && can_send {
                    self.send();
                }
            });
            ui.add_space(4.0);
        });
    }

    fn sidebar(&mut self, ctx: &egui::Context) {
        let mut workspace = std::mem::take(&mut self.workspace);
        let mut actions: Vec<Action> = Vec::new();
        let mut dirty = false;

        egui::SidePanel::left("sidebar")
            .default_width(300.0)
            .min_width(220.0)
            .max_width(380.0)
            .resizable(true)
            .show(ctx, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(self.section == SidebarSection::Collections, "Collections")
                        .clicked()
                    {
                        self.section = SidebarSection::Collections;
                    }
                    if ui
                        .selectable_label(self.section == SidebarSection::History, "History")
                        .clicked()
                    {
                        self.section = SidebarSection::History;
                    }
                    if ui
                        .selectable_label(self.section == SidebarSection::Environment, "Env")
                        .clicked()
                    {
                        self.section = SidebarSection::Environment;
                    }
                    if ui
                        .selectable_label(self.section == SidebarSection::Settings, "BYO")
                        .clicked()
                    {
                        self.section = SidebarSection::Settings;
                    }
                });
                ui.separator();

                match self.section {
                    SidebarSection::Collections => {
                        ui.horizontal(|ui| {
                            let response = ui.add(
                                egui::TextEdit::singleline(&mut self.new_collection)
                                    .hint_text("New collection")
                                    .desired_width(ui.available_width() - 34.0),
                            );
                            let submit = response.lost_focus()
                                && ui.input(|input| input.key_pressed(egui::Key::Enter));
                            if ui.button("+").clicked() || submit {
                                actions.push(Action::NewCollection);
                            }
                        });
                        ui.add_space(4.0);

                        if workspace.collections.is_empty() {
                            ui.add_space(6.0);
                            ui.label(egui::RichText::new("No collections yet.").weak());
                            ui.label(
                                egui::RichText::new(
                                    "Type a name above, then press + or Enter to create one.",
                                )
                                .weak(),
                            );
                            ui.add_space(6.0);
                        }

                        egui::ScrollArea::vertical()
                            .id_salt("collections_scroll")
                            .max_height((ui.available_height() - 120.0).max(80.0))
                            .show(ui, |ui| {
                                for (collection_index, collection) in
                                    workspace.collections.iter_mut().enumerate()
                                {
                                    ui.horizontal(|ui| {
                                        if ui.small_button("+").on_hover_text("Add request").clicked()
                                        {
                                            actions.push(Action::AddRequest(collection_index));
                                        }
                                        let name_edit = ui.add(
                                            egui::TextEdit::singleline(&mut collection.name)
                                                .desired_width(ui.available_width() - 52.0),
                                        );
                                        if name_edit.changed() {
                                            dirty = true;
                                        }
                                        if ui.small_button("x").on_hover_text("Delete").clicked() {
                                            actions.push(Action::DeleteCollection(collection_index));
                                        }
                                    });

                                    ui.indent(("requests", collection_index), |ui| {
                                        for (request_index, request) in
                                            collection.requests.iter_mut().enumerate()
                                        {
                                            ui.horizontal(|ui| {
                                                let selected = self.selected
                                                    == Some((collection_index, request_index));
                                                let label = egui::RichText::new(format!(
                                                    "{}  {}",
                                                    request.method.as_str(),
                                                    if request.name.is_empty() {
                                                        &request.url
                                                    } else {
                                                        &request.name
                                                    }
                                                ))
                                                .color(method_color(request.method));
                                                if ui.selectable_label(selected, label).clicked() {
                                                    actions.push(Action::SelectRequest(
                                                        collection_index,
                                                        request_index,
                                                    ));
                                                }
                                                if ui.small_button("x").clicked() {
                                                    actions.push(Action::DeleteRequest(
                                                        collection_index,
                                                        request_index,
                                                    ));
                                                }
                                            });
                                        }
                                    });
                                    ui.separator();
                                }
                            });

                        ui.add_space(4.0);
                        ui.separator();
                        ui.label(egui::RichText::new("Import Postman collection").weak());
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.import_path)
                                    .hint_text("C:\\path\\to\\collection.json")
                                    .desired_width((ui.available_width() - 140.0).max(80.0)),
                            );
                            if ui.button("Import").clicked() {
                                self.import(&mut workspace);
                                dirty = true;
                            }
                            if ui.button("Import cURL").clicked() {
                                self.curl_modal_open = true;
                                self.curl_error = None;
                                self.curl_pending_save = None;
                            }
                        });
                    }
                    SidebarSection::History => {
                        let mut replay = None;
                        egui::ScrollArea::vertical()
                            .id_salt("history_scroll")
                            .show(ui, |ui| {
                                if workspace.history.is_empty() {
                                    ui.label(egui::RichText::new("No requests yet.").weak());
                                }
                                for (index, entry) in workspace.history.iter().enumerate() {
                                    let status = entry
                                        .status
                                        .map(|code| format!("{code}"))
                                        .unwrap_or_else(|| "err".to_string());
                                    let color = entry
                                        .status
                                        .map(status_color)
                                        .unwrap_or(egui::Color32::from_rgb(0xd9, 0x30, 0x25));
                                    let label = egui::RichText::new(format!(
                                        "{} {} · {}",
                                        entry.method.as_str(),
                                        status,
                                        entry.url
                                    ))
                                    .color(color);
                                    if ui.selectable_label(false, label).clicked() {
                                        replay = Some(index);
                                    }
                                }
                            });
                        if let Some(index) = replay {
                            actions.push(Action::ReplayHistory(index));
                        }
                    }
                    SidebarSection::Environment => {
                        ui.label(egui::RichText::new("Variables ({{name}})").weak());
                        ui.add_space(4.0);
                        let mut env = std::mem::take(&mut workspace.environment);
                        egui::ScrollArea::vertical()
                            .id_salt("env_scroll")
                            .show(ui, |ui| {
                                egui::Grid::new("env_grid")
                                    .num_columns(3)
                                    .striped(true)
                                    .show(ui, |ui| {
                                        let mut changed = false;
                                        for var in env.vars.iter_mut() {
                                            changed |= ui.checkbox(&mut var.enabled, "").changed();
                                            changed |= ui
                                                .add(
                                                    egui::TextEdit::singleline(&mut var.key)
                                                        .hint_text("key")
                                                        .desired_width(90.0),
                                                )
                                                .changed();
                                            changed |= ui
                                                .add(
                                                    egui::TextEdit::singleline(&mut var.value)
                                                        .hint_text("value")
                                                        .desired_width(110.0),
                                                )
                                                .changed();
                                            ui.end_row();
                                        }
                                        if changed {
                                            dirty = true;
                                        }
                                    });
                                ui.horizontal(|ui| {
                                    if ui.button("+ var").clicked() {
                                        env.vars.push(EnvVar::default());
                                        dirty = true;
                                    }
                                    if ui.button("- last").clicked() {
                                        env.vars.pop();
                                        dirty = true;
                                    }
                                });
                            });
                        workspace.environment = env;
                    }
                    SidebarSection::Settings => {
                        let mut settings = workspace.settings.clone();
                        let mut test_webview = false;
                        let mut push_cloud = false;
                        let mut pull_cloud = false;

                        egui::ScrollArea::vertical()
                            .id_salt("settings_scroll")
                            .show(ui, |ui| {
                                ui.strong("BYO Cloud (Workspace Sync)");
                                dirty |= ui
                                    .checkbox(&mut settings.cloud.enabled, "Enable cloud sync")
                                    .changed();
                                ui.label(egui::RichText::new("Endpoint URL").weak());
                                dirty |= ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut settings.cloud.endpoint_url,
                                        )
                                        .hint_text("https://sync.example.com/workspace")
                                        .desired_width(ui.available_width() - 16.0),
                                    )
                                    .changed();
                                ui.label(egui::RichText::new("Bearer Token").weak());
                                dirty |= ui
                                    .add(
                                        egui::TextEdit::singleline(&mut settings.cloud.auth_token)
                                            .password(true)
                                            .hint_text("optional token")
                                            .desired_width(ui.available_width() - 16.0),
                                    )
                                    .changed();
                                ui.horizontal(|ui| {
                                    let ready = settings.cloud.enabled
                                        && !settings.cloud.endpoint_url.trim().is_empty();
                                    if ui
                                        .add_enabled(ready, egui::Button::new("Push"))
                                        .clicked()
                                    {
                                        push_cloud = true;
                                    }
                                    if ui
                                        .add_enabled(ready, egui::Button::new("Pull"))
                                        .clicked()
                                    {
                                        pull_cloud = true;
                                    }
                                });

                                ui.add_space(6.0);
                                ui.separator();
                                ui.strong("BYO Server (Proxy / Local)");
                                dirty |= ui
                                    .checkbox(
                                        &mut settings.server.enabled,
                                        "Route HTTP via custom proxy",
                                    )
                                    .changed();
                                ui.label(egui::RichText::new("Proxy URL").weak());
                                dirty |= ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut settings.server.proxy_url,
                                        )
                                        .hint_text("http://127.0.0.1:8080")
                                        .desired_width(ui.available_width() - 16.0),
                                    )
                                    .changed();
                                ui.horizontal(|ui| {
                                    ui.label("Local server port:");
                                    dirty |= ui
                                        .add(
                                            egui::DragValue::new(&mut settings.server.local_port)
                                                .range(1024..=65535),
                                        )
                                        .changed();
                                });

                                ui.add_space(6.0);
                                ui.separator();
                                ui.strong("BYO WebView");
                                ui.horizontal(|ui| {
                                    dirty |= ui
                                        .selectable_value(
                                            &mut settings.webview.mode,
                                            WebViewMode::SystemBrowser,
                                            "System",
                                        )
                                        .changed();
                                    dirty |= ui
                                        .selectable_value(
                                            &mut settings.webview.mode,
                                            WebViewMode::CustomExecutable,
                                            "Custom",
                                        )
                                        .changed();
                                    dirty |= ui
                                        .selectable_value(
                                            &mut settings.webview.mode,
                                            WebViewMode::Disabled,
                                            "Off",
                                        )
                                        .changed();
                                });
                                if settings.webview.mode == WebViewMode::CustomExecutable {
                                    ui.label(egui::RichText::new("Executable path").weak());
                                    dirty |= ui
                                        .add(
                                            egui::TextEdit::singleline(
                                                &mut settings.webview.executable_path,
                                            )
                                            .hint_text("msedge.exe")
                                            .desired_width(ui.available_width() - 16.0),
                                        )
                                        .changed();
                                    ui.label(egui::RichText::new("Args ({url} placeholder)").weak());
                                    dirty |= ui
                                        .add(
                                            egui::TextEdit::singleline(
                                                &mut settings.webview.extra_args,
                                            )
                                            .hint_text("--app={url}")
                                            .desired_width(ui.available_width() - 16.0),
                                        )
                                        .changed();
                                }
                                if ui.button("Open current URL in WebView").clicked() {
                                    test_webview = true;
                                }
                            });

                        workspace.settings = settings;
                        if test_webview {
                            let target = self.url.trim().to_string();
                            self.open_in_webview(&workspace.settings.webview, &target);
                        }
                        if push_cloud {
                            self.cloud_push(&workspace);
                        }
                        if pull_cloud {
                            self.cloud_pull(&mut workspace);
                            dirty = true;
                        }
                    }
                }
            });

        self.workspace = workspace;
        self.dirty |= dirty;

        for action in actions {
            match action {
                Action::NewCollection => {
                    let name = if self.new_collection.trim().is_empty() {
                        "New collection".to_string()
                    } else {
                        self.new_collection.trim().to_string()
                    };
                    self.workspace.collections.push(Collection {
                        id: new_id("col"),
                        name,
                        requests: Vec::new(),
                    });
                    self.new_collection.clear();
                    self.dirty = true;
                }
                Action::DeleteCollection(index) => {
                    if index < self.workspace.collections.len() {
                        self.workspace.collections.remove(index);
                        self.selected = selection_after_collection_removed(self.selected, index);
                        self.dirty = true;
                    }
                }
                Action::AddRequest(collection_index) => {
                    if let Some(collection) = self.workspace.collections.get_mut(collection_index) {
                        let request = SavedRequest {
                            id: new_id("req"),
                            // Empty name falls back to the URL in the sidebar, which
                            // keeps several new requests distinguishable.
                            name: String::new(),
                            method: self.method,
                            url: self.url.clone(),
                            headers: parse_header_lines(&self.headers_text),
                            body: self.body.clone(),
                            auth: self.auth.clone(),
                        };
                        collection.requests.push(request);
                        let index = collection.requests.len() - 1;
                        self.selected = Some((collection_index, index));
                        self.dirty = true;
                    }
                }
                Action::DeleteRequest(collection_index, request_index) => {
                    if let Some(collection) = self.workspace.collections.get_mut(collection_index) {
                        if request_index < collection.requests.len() {
                            collection.requests.remove(request_index);
                            self.selected = selection_after_request_removed(
                                self.selected,
                                collection_index,
                                request_index,
                            );
                            self.dirty = true;
                        }
                    }
                }
                Action::SelectRequest(collection_index, request_index) => {
                    let loaded = self
                        .workspace
                        .collections
                        .get(collection_index)
                        .and_then(|collection| collection.requests.get(request_index))
                        .map(load_request);

                    if let Some(loaded) = loaded {
                        self.method = loaded.method;
                        self.url = loaded.url;
                        self.headers_text = loaded.headers_text;
                        self.body = loaded.body;
                        self.auth = loaded.auth;
                        self.selected = Some((collection_index, request_index));
                    }
                }
                Action::ReplayHistory(index) => {
                    if let Some(entry) = self.workspace.history.get(index) {
                        self.method = entry.method;
                        self.url = entry.url.clone();
                    }
                }
            }
        }
    }

    fn import(&mut self, workspace: &mut Workspace) {
        let path = self.import_path.trim().to_string();
        if path.is_empty() {
            self.notice = Some("enter a path to a Postman collection .json".to_string());
            return;
        }

        match std::fs::read_to_string(&path) {
            Ok(text) => match postman::parse_collection(&text) {
                Ok(mut collections) => {
                    let count = collections.len();
                    workspace.collections.append(&mut collections);
                    self.notice = Some(format!("imported {count} collection(s) from {path}"));
                }
                Err(err) => self.notice = Some(format!("import failed: {err}")),
            },
            Err(err) => self.notice = Some(format!("cannot read {path}: {err}")),
        }
    }

    fn request_pane(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);

        if let Some((collection_index, request_index)) = self.selected {
            let mut renamed = false;
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Name").weak());
                if let Some(request) = self
                    .workspace
                    .collections
                    .get_mut(collection_index)
                    .and_then(|collection| collection.requests.get_mut(request_index))
                {
                    renamed = ui
                        .add(
                            egui::TextEdit::singleline(&mut request.name)
                                .hint_text("unnamed — the sidebar shows its URL")
                                .desired_width(280.0),
                        )
                        .changed();
                }
            });
            if renamed {
                self.dirty = true;
            }
        }

        ui.horizontal(|ui| {
            for (tab, label) in [
                (RequestTab::Headers, "Headers"),
                (RequestTab::Body, "Body"),
                (RequestTab::Auth, "Auth"),
            ] {
                if ui.selectable_label(self.tab == tab, label).clicked() {
                    self.tab = tab;
                }
            }
            if self.selected.is_some() {
                ui.separator();
                if ui
                    .button("Save")
                    .on_hover_text("Write these edits back to the selected request")
                    .clicked()
                {
                    self.save_selected();
                }
            }
            if let Some(notice) = &self.notice {
                ui.label(egui::RichText::new(notice).weak());
            }
        });
        ui.separator();

        match self.tab {
            RequestTab::Headers => {
                ui.label(egui::RichText::new("One per line: Key: Value").weak());
                let size = egui::vec2(ui.available_width(), ui.available_height().max(120.0));
                ui.add_sized(
                    size,
                    egui::TextEdit::multiline(&mut self.headers_text)
                        .code_editor()
                        .hint_text("Accept: application/json"),
                );
            }
            RequestTab::Body => {
                let size = egui::vec2(ui.available_width(), ui.available_height().max(120.0));
                ui.add_sized(
                    size,
                    egui::TextEdit::multiline(&mut self.body)
                        .code_editor()
                        .hint_text("{ \"hello\": \"world\" }"),
                );
            }
            RequestTab::Auth => self.auth_editor(ui),
        }
    }

    fn auth_editor(&mut self, ui: &mut egui::Ui) {
        let mut kind = match self.auth {
            Auth::None => 0,
            Auth::Bearer { .. } => 1,
            Auth::Basic { .. } => 2,
            Auth::ApiKey { .. } => 3,
        };

        egui::ComboBox::from_id_salt("auth_kind")
            .selected_text(match kind {
                1 => "Bearer token",
                2 => "Basic auth",
                3 => "API key",
                _ => "No auth",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut kind, 0, "No auth");
                ui.selectable_value(&mut kind, 1, "Bearer token");
                ui.selectable_value(&mut kind, 2, "Basic auth");
                ui.selectable_value(&mut kind, 3, "API key");
            });

        match kind {
            1 => {
                if !matches!(self.auth, Auth::Bearer { .. }) {
                    self.auth = Auth::Bearer {
                        token: String::new(),
                    };
                }
                if let Auth::Bearer { token } = &mut self.auth {
                    ui.add(
                        egui::TextEdit::singleline(token)
                            .hint_text("token")
                            .desired_width(f32::INFINITY),
                    );
                }
            }
            2 => {
                if !matches!(self.auth, Auth::Basic { .. }) {
                    self.auth = Auth::Basic {
                        username: String::new(),
                        password: String::new(),
                    };
                }
                if let Auth::Basic { username, password } = &mut self.auth {
                    ui.add(
                        egui::TextEdit::singleline(username)
                            .hint_text("username")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add(
                        egui::TextEdit::singleline(password)
                            .hint_text("password")
                            .password(true)
                            .desired_width(f32::INFINITY),
                    );
                }
            }
            3 => {
                if !matches!(self.auth, Auth::ApiKey { .. }) {
                    self.auth = Auth::ApiKey {
                        key: String::new(),
                        value: String::new(),
                        location: ApiKeyLocation::Header,
                    };
                }
                if let Auth::ApiKey {
                    key,
                    value,
                    location,
                } = &mut self.auth
                {
                    ui.add(
                        egui::TextEdit::singleline(key)
                            .hint_text("X-Api-Key")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add(
                        egui::TextEdit::singleline(value)
                            .hint_text("value")
                            .desired_width(f32::INFINITY),
                    );
                    ui.horizontal(|ui| {
                        ui.selectable_value(location, ApiKeyLocation::Header, "In header");
                        ui.selectable_value(location, ApiKeyLocation::Query, "In query");
                    });
                }
            }
            _ => {
                self.auth = Auth::None;
            }
        }
    }

    fn response_pane(&mut self, ui: &mut egui::Ui) {
        if let Some(error) = &self.error {
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(error)
                    .color(egui::Color32::from_rgb(0xd9, 0x30, 0x25))
                    .monospace(),
            );
            return;
        }

        let Some(response) = &self.response else {
            ui.add_space(16.0);
            ui.label(egui::RichText::new("No response yet — press Send.").weak());
            return;
        };

        let content_type = response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.as_str());
        let body = pretty_body(&response.body, content_type);
        let status = response.status;
        let status_text = response.status_text.clone();
        let elapsed_ms = response.elapsed.as_millis();
        let raw_len = response.body.len();
        let resp_headers = response.headers.clone();

        let mut copy_body = false;
        let mut export_curl = false;
        let mut open_webview = false;
        let is_html = content_type
            .map(|value| value.to_ascii_lowercase().contains("html"))
            .unwrap_or(false)
            || body.trim_start().starts_with('<');

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("{status} {status_text}"))
                    .color(status_color(status))
                    .strong(),
            );
            ui.label(
                egui::RichText::new(format!("· {elapsed_ms} ms · {raw_len} bytes")).weak(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Export as cURL").clicked() {
                    export_curl = true;
                }
                if ui.button("Copy").clicked() {
                    copy_body = true;
                }
                if is_html && ui.button("Open in WebView").clicked() {
                    open_webview = true;
                }
            });
        });

        ui.add_space(2.0);
        egui::CollapsingHeader::new(format!("Headers ({})", resp_headers.len()))
            .default_open(false)
            .show(ui, |ui| {
                for (name, value) in &resp_headers {
                    ui.label(egui::RichText::new(format!("{name}: {value}")).monospace());
                }
            });

        let is_json = content_type
            .map(|value| value.to_ascii_lowercase().contains("json"))
            .unwrap_or(false)
            || body.trim_start().starts_with('{')
            || body.trim_start().starts_with('[');

        egui::ScrollArea::vertical()
            .id_salt("response_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if is_json {
                    let job = highlight::json_layout_job(ui, &body);
                    ui.add(egui::Label::new(job).wrap_mode(egui::TextWrapMode::Extend));
                } else {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&body).monospace())
                            .wrap_mode(egui::TextWrapMode::Extend),
                    );
                }
            });

        if copy_body {
            self.copy_to_clipboard(&body, "Copied response body");
        }
        if export_curl {
            let cmd = curl::format_curl(
                self.method,
                &self.url,
                &parse_header_lines(&self.headers_text),
                &self.body,
                &self.auth,
            );
            self.copy_to_clipboard(&cmd, "Copied cURL command");
        }
        if open_webview {
            let preview_path = std::env::temp_dir().join("rustman-preview.html");
            match std::fs::write(&preview_path, &body) {
                Ok(()) => {
                    let target = preview_path.to_string_lossy().into_owned();
                    let cfg = self.workspace.settings.webview.clone();
                    self.open_in_webview(&cfg, &target);
                }
                Err(err) => self.error = Some(format!("preview write error: {err}")),
            }
        }
    }

    fn open_in_webview(&mut self, cfg: &rustman::model::WebViewConfig, target: &str) {
        if target.trim().is_empty() {
            self.error = Some("no URL or file to open in WebView".to_string());
            return;
        }
        match cfg.mode {
            WebViewMode::Disabled => {
                self.notice = Some("BYO WebView is disabled in settings".to_string());
            }
            WebViewMode::SystemBrowser => {
                let res = if cfg!(windows) {
                    std::process::Command::new("cmd")
                        .args(["/C", "start", "", target])
                        .spawn()
                } else if cfg!(target_os = "macos") {
                    std::process::Command::new("open").arg(target).spawn()
                } else {
                    std::process::Command::new("xdg-open").arg(target).spawn()
                };
                match res {
                    Ok(_) => self.notice = Some("Opened in system browser".to_string()),
                    Err(err) => self.error = Some(format!("failed to open browser: {err}")),
                }
            }
            WebViewMode::CustomExecutable => {
                let exe = cfg.executable_path.trim();
                if exe.is_empty() {
                    self.error = Some("set WebView executable path in BYO settings".to_string());
                    return;
                }
                let args: Vec<String> = if cfg.extra_args.trim().is_empty() {
                    vec![target.to_string()]
                } else {
                    let mut replaced = false;
                    let mut out: Vec<String> = cfg
                        .extra_args
                        .split_whitespace()
                        .map(|part| {
                            if part.contains("{url}") {
                                replaced = true;
                                part.replace("{url}", target)
                            } else {
                                part.to_string()
                            }
                        })
                        .collect();
                    if !replaced {
                        out.push(target.to_string());
                    }
                    out
                };
                match std::process::Command::new(exe).args(&args).spawn() {
                    Ok(_) => self.notice = Some(format!("Opened in {exe}")),
                    Err(err) => self.error = Some(format!("failed to launch {exe}: {err}")),
                }
            }
        }
    }

    fn cloud_push(&mut self, workspace: &Workspace) {
        #[derive(serde::Serialize)]
        struct SyncPayload<'a> {
            collections: &'a [Collection],
            environment: &'a rustman::model::Environment,
        }
        let url = workspace.settings.cloud.endpoint_url.trim().to_string();
        let token = workspace.settings.cloud.auth_token.trim().to_string();
        let Ok(body) = serde_json::to_string_pretty(&SyncPayload {
            collections: &workspace.collections,
            environment: &workspace.environment,
        }) else {
            self.error = Some("failed to serialize workspace for cloud sync".to_string());
            return;
        };

        let result = sync_request(Method::Put, &url, &token, Some(body));
        match result {
            Ok((status, _)) if (200..300).contains(&status) => {
                self.error = None;
                self.notice = Some(format!("Pushed workspace to BYO cloud ({status})"));
            }
            Ok((status, text)) => {
                self.error = Some(format!("cloud push failed ({status}): {text}"));
            }
            Err(err) => self.error = Some(format!("cloud push error: {err}")),
        }
    }

    fn cloud_pull(&mut self, workspace: &mut Workspace) {
        #[derive(serde::Deserialize)]
        struct SyncPayload {
            #[serde(default)]
            collections: Vec<Collection>,
            #[serde(default)]
            environment: Option<rustman::model::Environment>,
        }
        let url = workspace.settings.cloud.endpoint_url.trim().to_string();
        let token = workspace.settings.cloud.auth_token.trim().to_string();
        match sync_request(Method::Get, &url, &token, None) {
            Ok((status, text)) if (200..300).contains(&status) => {
                match serde_json::from_str::<SyncPayload>(&text) {
                    Ok(payload) => {
                        workspace.collections = payload.collections;
                        if let Some(env) = payload.environment {
                            workspace.environment = env;
                        }
                        self.selected = None;
                        self.error = None;
                        self.notice = Some(format!(
                            "Pulled {} collection(s) from BYO cloud",
                            workspace.collections.len()
                        ));
                    }
                    Err(err) => {
                        self.error = Some(format!("invalid cloud workspace JSON: {err}"));
                    }
                }
            }
            Ok((status, text)) => {
                self.error = Some(format!("cloud pull failed ({status}): {text}"));
            }
            Err(err) => self.error = Some(format!("cloud pull error: {err}")),
        }
    }

    fn copy_to_clipboard(&mut self, text: &str, ok_notice: &str) {
        match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.to_string())) {
            Ok(()) => self.notice = Some(ok_notice.to_string()),
            Err(err) => self.error = Some(format!("clipboard error: {err}")),
        }
    }

    fn curl_modal(&mut self, ctx: &egui::Context) {
        if !self.curl_modal_open {
            return;
        }
        let mut open = self.curl_modal_open;
        egui::Window::new("Import cURL")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .show(ctx, |ui| {
                if self.curl_pending_save.is_none() {
                    ui.label("Paste a curl command (supports single/double quotes and \\ line continuations):");
                    ui.add(
                        egui::TextEdit::multiline(&mut self.curl_input)
                            .code_editor()
                            .desired_rows(6)
                            .desired_width(f32::INFINITY)
                            .hint_text("curl -X POST 'https://httpbin.org/post' -H 'Content-Type: application/json' -d '{\"hi\":1}'"),
                    );
                    if let Some(err) = &self.curl_error {
                        ui.colored_label(egui::Color32::from_rgb(0xd9, 0x30, 0x25), err);
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Parse").clicked() {
                            match curl::parse_curl(&self.curl_input) {
                                Ok(parsed) => {
                                    self.method = parsed.method;
                                    self.url = parsed.url.clone();
                                    self.headers_text = headers_to_text(&parsed.headers);
                                    self.body = parsed.body.clone();
                                    self.auth = parsed.auth.clone();
                                    self.selected = None;
                                    self.error = None;
                                    self.curl_error = None;
                                    self.notice = Some("Loaded cURL into editor".to_string());
                                    self.curl_pending_save = Some(parsed.into_saved_request());
                                }
                                Err(err) => self.curl_error = Some(err),
                            }
                        }
                        if ui.button("Cancel").clicked() {
                            self.curl_modal_open = false;
                        }
                    });
                } else {
                    ui.label("Request loaded into the editor. Save to a collection?");
                    ui.add_space(4.0);
                    let mut chosen: Option<usize> = None;
                    for (idx, col) in self.workspace.collections.iter().enumerate() {
                        if ui.button(&col.name).clicked() {
                            chosen = Some(idx);
                        }
                    }
                    if let Some(col_idx) = chosen {
                        if let Some(req) = self.curl_pending_save.take() {
                            self.workspace.collections[col_idx].requests.push(req);
                            let req_idx = self.workspace.collections[col_idx].requests.len() - 1;
                            self.selected = Some((col_idx, req_idx));
                            self.dirty = true;
                            self.notice = Some(format!(
                                "Saved to {}",
                                self.workspace.collections[col_idx].name
                            ));
                            self.curl_modal_open = false;
                        }
                    }
                    ui.separator();
                    if ui.button("Don't save").clicked() {
                        self.curl_pending_save = None;
                        self.curl_modal_open = false;
                    }
                }
            });
        if !open {
            self.curl_modal_open = false;
            self.curl_pending_save = None;
        }
    }
}

impl eframe::App for Rustman {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_replies();
        self.interpolated_vars = interp::vars_from(&self.workspace.environment);
        if self.in_flight {
            ctx.request_repaint_after(Duration::from_millis(50));
        }

        self.top_bar(ctx);

        // The response panel is added before the sidebar so it spans the whole
        // window width; panels only occupy what earlier panels leave behind.
        egui::TopBottomPanel::bottom("response_panel")
            .resizable(true)
            .default_height(300.0)
            .min_height(140.0)
            .show(ctx, |ui| self.response_pane(ui));

        self.sidebar(ctx);

        egui::CentralPanel::default().show(ctx, |ui| self.request_pane(ui));

        self.curl_modal(ctx);

        if self.dirty {
            self.dirty = false;
            self.persist();
        }
    }
}

/// Headless smoke test: performs one GET through the real engine and prints the
/// result. Used to verify the network stack without a display.
fn selftest() -> i32 {
    let (reply_tx, reply_rx) = channel::<Reply>();
    let job_tx = spawn_engine(reply_tx);

    let job = Job {
        method: Method::Get,
        url: "https://httpbin.org/get".to_string(),
        headers: Vec::new(),
        body: None,
        auth: Auth::None,
        proxy_url: None,
    };

    if job_tx.send(job).is_err() {
        eprintln!("selftest: the http engine is not running");
        return 1;
    }

    match reply_rx.recv_timeout(Duration::from_secs(60)) {
        Ok(Reply { result: Ok(data) }) => {
            println!(
                "selftest ok: status={} elapsed={}ms bytes={}",
                data.status,
                data.elapsed.as_millis(),
                data.body.len()
            );
            let preview: String = pretty_body(&data.body, None).chars().take(400).collect();
            println!("{preview}");
            0
        }
        Ok(Reply { result: Err(err) }) => {
            eprintln!("selftest failed: {err}");
            1
        }
        Err(err) => {
            eprintln!("selftest timed out: {err}");
            1
        }
    }
}

fn main() -> eframe::Result<()> {
    if std::env::args().skip(1).any(|arg| arg == "--selftest") {
        std::process::exit(selftest());
    }

    let (reply_tx, reply_rx) = channel::<Reply>();
    let job_tx = spawn_engine(reply_tx);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([860.0, 520.0])
            .with_title("Rustman"),
        ..Default::default()
    };

    eframe::run_native(
        "Rustman",
        options,
        Box::new(move |_cc| Ok(Box::new(Rustman::new(job_tx, reply_rx)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_a_collection_keeps_the_selection_aligned() {
        assert_eq!(
            selection_after_collection_removed(Some((2, 0)), 0),
            Some((1, 0))
        );
        assert_eq!(selection_after_collection_removed(Some((1, 3)), 1), None);
        assert_eq!(
            selection_after_collection_removed(Some((0, 0)), 2),
            Some((0, 0))
        );
        assert_eq!(selection_after_collection_removed(None, 0), None);
    }

    #[test]
    fn deleting_a_request_shifts_or_clears_the_selection() {
        assert_eq!(
            selection_after_request_removed(Some((1, 2)), 1, 0),
            Some((1, 1))
        );
        assert_eq!(selection_after_request_removed(Some((1, 0)), 1, 0), None);
        assert_eq!(
            selection_after_request_removed(Some((0, 2)), 1, 0),
            Some((0, 2))
        );
        assert_eq!(
            selection_after_request_removed(Some((1, 1)), 1, 3),
            Some((1, 1))
        );
    }

    #[test]
    fn selecting_a_request_loads_every_editor_field() {
        let request = SavedRequest {
            id: "req-1".to_string(),
            name: "Get IP".to_string(),
            method: Method::Post,
            url: "https://httpbin.org/post".to_string(),
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: "{\"a\":1}".to_string(),
            auth: Auth::Bearer {
                token: "tok".to_string(),
            },
        };

        let loaded = load_request(&request);
        assert_eq!(loaded.method, Method::Post);
        assert_eq!(loaded.url, "https://httpbin.org/post");
        assert_eq!(loaded.headers_text, "Content-Type: application/json");
        assert_eq!(loaded.body, "{\"a\":1}");
        assert!(matches!(loaded.auth, Auth::Bearer { ref token } if token == "tok"));
    }

    fn vars() -> HashMap<String, String> {
        HashMap::from([
            ("base".to_string(), "https://httpbin.org".to_string()),
            ("token".to_string(), "abc".to_string()),
            ("user".to_string(), "priyag".to_string()),
        ])
    }

    #[test]
    fn interpolation_reaches_url_headers_and_body() {
        let job = build_job(
            Method::Get,
            "{{base}}/get",
            "Authorization: Bearer {{token}}",
            "{\"t\":\"{{token}}\"}",
            &Auth::None,
            &vars(),
            None,
        )
        .expect("a job");

        assert_eq!(job.url, "https://httpbin.org/get");
        assert_eq!(
            job.headers,
            vec![("Authorization".to_string(), "Bearer abc".to_string())]
        );
        assert_eq!(job.body.as_deref(), Some("{\"t\":\"abc\"}"));
    }

    #[test]
    fn auth_is_interpolated_before_sending() {
        let auth = Auth::Basic {
            username: "{{user}}".to_string(),
            password: "{{token}}".to_string(),
        };
        let job = build_job(Method::Get, "{{base}}/x", "", "", &auth, &vars(), None).expect("a job");
        assert_eq!(
            job.auth,
            Auth::Basic {
                username: "priyag".to_string(),
                password: "abc".to_string()
            }
        );
    }

    #[test]
    fn empty_url_after_interpolation_sends_nothing() {
        assert!(build_job(Method::Get, "   ", "", "", &Auth::None, &HashMap::new(), None).is_none());
    }

    #[test]
    fn unknown_variables_are_reported_and_left_verbatim() {
        let vars = HashMap::new();
        let job = build_job(
            Method::Get,
            "{{base}}/x",
            "X-Thing: {{nope}}",
            "",
            &Auth::None,
            &vars,
            None,
        )
        .expect("a job");

        assert_eq!(job.url, "{{base}}/x");
        assert_eq!(
            unresolved_vars(&job, &vars),
            vec!["base".to_string(), "nope".to_string()]
        );
    }
}

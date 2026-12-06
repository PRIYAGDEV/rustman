//! Rustman — a native Rust HTTP client.
//!
//! The binary is a thin egui shell over the library: it owns the workspace
//! document, renders the panels and forwards requests to the http thread.

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use eframe::egui;
use rustman::http::spawn_engine;
use rustman::model::{
    new_id, ApiKeyLocation, Auth, Collection, EnvVar, Job, Method, Reply, ResponseData, SavedRequest,
};
use rustman::store::Workspace;
use rustman::{highlight, interp, postman};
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

    fn interpolate(&self, text: &str) -> String {
        interp::interpolate(text, &self.interpolated_vars)
    }

    fn send(&mut self) {
        let url = self.interpolate(self.url.trim());
        if url.is_empty() {
            return;
        }

        let headers = parse_header_lines(&self.headers_text)
            .into_iter()
            .map(|(key, value)| (self.interpolate(&key), self.interpolate(&value)))
            .collect::<Vec<_>>();

        let body = if self.body.trim().is_empty() {
            None
        } else {
            Some(self.interpolate(&self.body))
        };

        let auth = match &self.auth {
            Auth::None => Auth::None,
            Auth::Bearer { token } => Auth::Bearer {
                token: self.interpolate(token),
            },
            Auth::Basic { username, password } => Auth::Basic {
                username: self.interpolate(username),
                password: self.interpolate(password),
            },
            Auth::ApiKey {
                key,
                value,
                location,
            } => Auth::ApiKey {
                key: self.interpolate(key),
                value: self.interpolate(value),
                location: *location,
            },
        };

        let job = Job {
            method: self.method,
            url: url.clone(),
            headers,
            body,
            auth,
        };

        match self.job_tx.send(job) {
            Ok(()) => {
                self.in_flight = true;
                self.error = None;
                self.last_sent = Some((self.method, url));
            }
            Err(_) => self.error = Some("the http engine is no longer running".to_string()),
        }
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

                        egui::ScrollArea::vertical()
                            .id_salt("collections_scroll")
                            .max_height(ui.available_height() - 120.0)
                            .show(ui, |ui| {
                                for (collection_index, collection) in
                                    workspace.collections.iter_mut().enumerate()
                                {
                                    ui.horizontal(|ui| {
                                        if ui.small_button("+").on_hover_text("Add request").clicked()
                                        {
                                            actions.push(Action::AddRequest(collection_index));
                                        }
                                        ui.add(
                                            egui::TextEdit::singleline(&mut collection.name)
                                                .desired_width(ui.available_width() - 52.0),
                                        );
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
                                    .desired_width(ui.available_width() - 60.0),
                            );
                            if ui.button("Import").clicked() {
                                self.import(&mut workspace);
                                dirty = true;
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
                                        for var in env.vars.iter_mut() {
                                            ui.checkbox(&mut var.enabled, "");
                                            ui.add(
                                                egui::TextEdit::singleline(&mut var.key)
                                                    .hint_text("key")
                                                    .desired_width(90.0),
                                            );
                                            ui.add(
                                                egui::TextEdit::singleline(&mut var.value)
                                                    .hint_text("value")
                                                    .desired_width(110.0),
                                            );
                                            ui.end_row();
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
                        self.selected = None;
                        self.dirty = true;
                    }
                }
                Action::AddRequest(collection_index) => {
                    if let Some(collection) = self.workspace.collections.get_mut(collection_index) {
                        let request = SavedRequest {
                            id: new_id("req"),
                            name: "New request".to_string(),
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
                            self.selected = None;
                            self.dirty = true;
                        }
                    }
                }
                Action::SelectRequest(collection_index, request_index) => {
                    if let Some(request) = self
                        .workspace
                        .collections
                        .get(collection_index)
                        .and_then(|collection| collection.requests.get(request_index))
                    {
                        self.method = request.method;
                        self.url = request.url.clone();
                        self.headers_text = headers_to_text(&request.headers);
                        self.body = request.body.clone();
                        self.auth = request.auth.clone();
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
            if let Some(notice) = &self.notice {
                ui.label(egui::RichText::new(notice).weak());
            }
        });
        ui.separator();

        match self.tab {
            RequestTab::Headers => {
                ui.label(egui::RichText::new("One per line: Key: Value").weak());
                ui.add(
                    egui::TextEdit::multiline(&mut self.headers_text)
                        .code_editor()
                        .desired_rows(6)
                        .hint_text("Accept: application/json"),
                );
            }
            RequestTab::Body => {
                ui.add(
                    egui::TextEdit::multiline(&mut self.body)
                        .code_editor()
                        .desired_rows(8)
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

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("{} {}", response.status, response.status_text))
                    .color(status_color(response.status))
                    .strong(),
            );
            ui.label(
                egui::RichText::new(format!(
                    "· {} ms · {} bytes",
                    response.elapsed.as_millis(),
                    response.body.len()
                ))
                .weak(),
            );
        });

        ui.add_space(2.0);
        egui::CollapsingHeader::new(format!("Headers ({})", response.headers.len()))
            .default_open(false)
            .show(ui, |ui| {
                for (name, value) in &response.headers {
                    ui.label(egui::RichText::new(format!("{name}: {value}")).monospace());
                }
            });

        let content_type = response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.as_str());
        let body = pretty_body(&response.body, content_type);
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
                        egui::Label::new(egui::RichText::new(body).monospace())
                            .wrap_mode(egui::TextWrapMode::Extend),
                    );
                }
            });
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
        self.sidebar(ctx);

        egui::TopBottomPanel::bottom("response_panel")
            .resizable(true)
            .default_height(320.0)
            .min_height(120.0)
            .show(ctx, |ui| self.response_pane(ui));

        egui::CentralPanel::default().show(ctx, |ui| self.request_pane(ui));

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

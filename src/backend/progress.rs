use crate::indexer::ProgressReporter;
use tower_lsp::lsp_types::*;
use tower_lsp::Client;

/// `$/progress` notification — reports workspace indexing status to the editor.
pub(super) enum KotlinProgress {}
impl tower_lsp::lsp_types::notification::Notification for KotlinProgress {
    type Params = ProgressParams;
    const METHOD: &'static str = "$/progress";
}

/// Sends LSP `$/progress` notifications via `tower_lsp::Client`.
///
/// A singleton holder process can serve several connections over one
/// shared session (its own stdio client plus relayed clients on the
/// shared TCP endpoint), and every connection's client waits on the
/// indexing progress token for ITS initialize — so progress is broadcast
/// to every registered client, not just the first connection's. Clients
/// are registered once per connection (`register_client`); disconnected
/// clients linger in the registry until process exit (bounded by the
/// connection count, and sends to a dead socket are ignored).
pub(crate) struct LspProgressReporter {
    clients: std::sync::Mutex<Vec<Client>>,
}

impl LspProgressReporter {
    pub(crate) fn new() -> Self {
        Self {
            clients: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn register_client(&self, client: Client) {
        self.clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(client);
    }

    fn registered_clients(&self) -> Vec<Client> {
        self.clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl ProgressReporter for LspProgressReporter {
    async fn begin(&self, token: &NumberOrString, message: &str) {
        for client in self.registered_clients() {
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                client.send_request::<tower_lsp::lsp_types::request::WorkDoneProgressCreate>(
                    WorkDoneProgressCreateParams {
                        token: token.clone(),
                    },
                ),
            )
            .await;
            client
                .send_notification::<KotlinProgress>(ProgressParams {
                    token: token.clone(),
                    value: ProgressParamsValue::WorkDone(WorkDoneProgress::Begin(
                        WorkDoneProgressBegin {
                            title: "kmp-lsp".into(),
                            cancellable: Some(false),
                            message: Some(message.to_owned()),
                            percentage: Some(0),
                        },
                    )),
                })
                .await;
        }
    }

    async fn report(&self, token: &NumberOrString, done: usize, total: usize) {
        let pct = ((done * 100).checked_div(total).unwrap_or(0)) as u32;
        for client in self.registered_clients() {
            client
                .send_notification::<KotlinProgress>(ProgressParams {
                    token: token.clone(),
                    value: ProgressParamsValue::WorkDone(WorkDoneProgress::Report(
                        WorkDoneProgressReport {
                            cancellable: Some(false),
                            message: Some(format!("{done}/{total} files…")),
                            percentage: Some(pct),
                        },
                    )),
                })
                .await;
        }
    }

    async fn end(&self, token: &NumberOrString, message: &str) {
        for client in self.registered_clients() {
            client
                .send_notification::<KotlinProgress>(ProgressParams {
                    token: token.clone(),
                    value: ProgressParamsValue::WorkDone(WorkDoneProgress::End(
                        WorkDoneProgressEnd {
                            message: Some(message.to_owned()),
                        },
                    )),
                })
                .await;
        }
    }
}

pub mod client;
mod event_hub;
pub mod schema;
mod server;
mod status;
mod subscriptions;
mod wait;

pub use event_hub::EventHub;
pub use server::ServerHandle;
pub(crate) use server::{api_method_name, start_server_with_stop_control};
pub use status::{read_runtime_status_at, RuntimeStatus};

use std::path::PathBuf;

use tokio::sync::mpsc;

use crate::api::schema::Request;

pub const SOCKET_PATH_ENV_VAR: &str = "HERDR_SOCKET_PATH";

pub(crate) fn request_changes_ui(request: &Request) -> bool {
    request.method.operation().changes_ui
}

pub struct ApiRequestMessage {
    pub request: Request,
    pub respond_to: std::sync::mpsc::Sender<String>,
    pub response_write_complete: Option<std::sync::mpsc::Receiver<()>>,
}

pub type ApiRequestSender = mpsc::UnboundedSender<ApiRequestMessage>;

pub fn socket_path() -> PathBuf {
    crate::session::active_api_socket_path()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::{
        CollaborationActivity, CollaborationLeaveParams, CollaborationRole,
        CollaborationUpdateParams, EmptyParams, Method,
    };

    #[test]
    fn collaboration_presence_mutations_invalidate_the_ui() {
        let update = Request {
            id: "update".into(),
            method: Method::CollaborationUpdate(CollaborationUpdateParams {
                participant_id: "participant".into(),
                display_name: "Participant".into(),
                color: "#0969da".into(),
                role: CollaborationRole::Editor,
                activity: CollaborationActivity::Active,
                surface: "web".into(),
                workspace_id: None,
                tab_id: None,
                pane_id: Some("pane".into()),
                typing: false,
            }),
        };
        let leave = Request {
            id: "leave".into(),
            method: Method::CollaborationLeave(CollaborationLeaveParams {
                participant_id: "participant".into(),
            }),
        };
        let list = Request {
            id: "list".into(),
            method: Method::CollaborationList(EmptyParams {}),
        };

        assert!(request_changes_ui(&update));
        assert!(request_changes_ui(&leave));
        assert!(!request_changes_ui(&list));
    }
}

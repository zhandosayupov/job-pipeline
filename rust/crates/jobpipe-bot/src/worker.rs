//! A stand-in until the port of the worker API is merged.
use std::sync::Arc;

use jobpipe_core::{clock::Clock, config::Config, notifier::Notifier};

use crate::http::Router;

pub const CODE_PENDING: &str = "code.pending";
pub const CODE_VALUE: &str = "code.value";
pub const CODE_OFFERED: &str = "code.offered";
pub const CODE_SINCE: &str = "code.since";
pub const VIEW_FLAG: &str = "worker.view";
pub struct WorkerApi;
impl WorkerApi {
    pub fn new(
        _: Arc<Config>,
        _: Arc<dyn Clock + Send + Sync>,
        _: Arc<dyn Notifier + Send + Sync>,
        _: Option<()>,
    ) -> Self {
        Self
    }
    pub fn routes(self: Arc<Self>, router: Router) -> Router {
        router
    }
}

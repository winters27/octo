//! A seeded copy of run_caller.rs whose token has a public constructor.

#[derive(Clone, Debug, PartialEq)]
pub struct DashboardAdmin {
    user: String,
}

impl DashboardAdmin {
    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn new(user: String) -> Self {
        Self { user }
    }

    #[cfg(test)]
    pub(crate) fn for_test(user: &str) -> Self {
        DashboardAdmin {
            user: user.to_string(),
        }
    }
}

pub struct AdminRun(pub RunCaller);

impl FromRequestParts<AppState> for AdminRun {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Infallible> {
        todo!()
    }
}

fn run_caller(caller: Option<&AdminCaller>, navidrome_user: Option<&str>) -> RunCaller {
    let user = navidrome_user.unwrap_or_default().to_string();
    RunCaller::Dashboard(DashboardAdmin { user })
}

pub(crate) fn queued_job_caller(job: &UpgradeJob) -> RunCaller {
    let user = job.requested_by.clone();
    RunCaller::Dashboard(DashboardAdmin { user })
}

pub(crate) fn via_of(_admin: &DashboardAdmin) -> Via {
    Via::Dashboard
}

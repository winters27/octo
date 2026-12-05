//! Who a dashboard request runs as, and the caller of a queued upgrade job.

use super::*;

fn caller(user: Option<&str>, kind: AdminCallerKind) -> AdminCaller {
    AdminCaller::new(user.map(str::to_string), kind)
}

fn dashboard(user: &str) -> RunCaller {
    RunCaller::Dashboard(DashboardAdmin::for_test(user))
}

fn app(user: Option<&str>) -> RunCaller {
    RunCaller::App {
        user: user.map(str::to_string),
    }
}

/// T-R2x. A dashboard sign-in with a name runs as the dashboard whatever the browse session says;
/// a blank name falls back to an app caller. Fails without the change because there is no
/// dashboard caller at the base (every route reads the gates for the browse user).
#[test]
fn a_dashboard_sign_in_runs_as_the_dashboard() {
    let root = caller(Some("root"), AdminCallerKind::Dashboard);
    assert_eq!(run_caller(Some(&root), None), dashboard("root"));
    assert_eq!(run_caller(Some(&root), Some("alice")), dashboard("root"));
    let blank = caller(Some("  "), AdminCallerKind::Dashboard);
    assert_eq!(run_caller(Some(&blank), Some("alice")), app(Some("alice")));
    assert_eq!(run_caller(Some(&blank), None), app(None));
}

/// T-R2x. With the sign-in off the browse session's person is the dashboard admin; with no browse
/// session (or a blank one) the run is an app caller with no name, so the edit and fix routes keep
/// their "Sign in with a username..." answer. Fails without the change if step 2 or 3 of
/// `run_caller` were missing (a nameless dashboard token, or the browse user dropped).
#[test]
fn with_the_sign_in_off_the_browse_session_names_the_dashboard_admin() {
    let off = caller(None, AdminCallerKind::SignInOff);
    assert_eq!(run_caller(Some(&off), Some("alice")), dashboard("alice"));
    assert_eq!(run_caller(Some(&off), None), app(None));
    assert_eq!(run_caller(Some(&off), Some("  ")), app(None));
}

/// T-R2x. Every other kind (the recovery code, the Octo app's sign-ins, the Family page's) runs as
/// an app caller named by the gate, else by the browse session. Fails without the change if any
/// of them reached the dashboard path.
#[test]
fn every_other_kind_runs_as_an_app() {
    let kinds = [
        AdminCallerKind::Recovery,
        AdminCallerKind::NavidromeAdmin,
        AdminCallerKind::Listener,
        AdminCallerKind::FamilyMember,
        AdminCallerKind::FamilyManager,
    ];
    for kind in kinds {
        let bob = caller(Some("bob"), kind);
        assert_eq!(run_caller(Some(&bob), Some("alice")), app(Some("bob")));
        let unnamed = caller(None, kind);
        assert_eq!(run_caller(Some(&unnamed), Some("alice")), app(Some("alice")));
        assert_eq!(run_caller(Some(&unnamed), None), app(None));
    }
}

/// T-R2x. A request the gate let through with no caller runs as an app caller named by the browse
/// session. Fails without the change if a missing caller were read as the dashboard.
#[test]
fn no_caller_runs_as_an_app_named_by_the_browse_session() {
    assert_eq!(run_caller(None, Some("alice")), app(Some("alice")));
    assert_eq!(run_caller(None, None), app(None));
}

/// T-R2x. A queued job runs as the dashboard only with the dashboard mark, and both callers name
/// the job's own asker. Fails without the change because a job has no `via` at the base and the
/// runner always resolves the asker's app gates.
#[test]
fn a_queued_job_runs_as_the_dashboard_only_with_the_dashboard_mark() {
    let mut job = UpgradeJob {
        requested_by: "hana".into(),
        ..Default::default()
    };
    assert_eq!(queued_job_caller(&job), app(Some("hana")));
    job.via = Some(via_of(&DashboardAdmin::for_test("root")));
    assert_eq!(job.via, Some(Via::Dashboard));
    assert_eq!(queued_job_caller(&job), dashboard("hana"));
}

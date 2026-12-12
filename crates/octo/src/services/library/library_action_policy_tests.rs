//! The Library actions policy: one answer per caller, from the saved settings.

use super::*;

/// Library actions on, rehearsal as given, alice, " Bob " and a blank on the allowed list, every
/// action switched on except Delete.
fn saved(rehearsal: bool) -> LibraryActionSettings {
    let base = LibraryActionSettings::default();
    let actions = base
        .effective_actions()
        .into_iter()
        .map(|action| LibraryActionDefinition {
            enabled: action.action != LibraryAction::Delete,
            ..action
        })
        .collect();
    LibraryActionSettings {
        enabled: true,
        dry_run: rehearsal,
        allowed_users: vec!["alice".into(), " Bob ".into(), " ".into()],
        actions,
        ..base
    }
}

fn policy(caller: RunCaller, settings: &LibraryActionSettings) -> LibraryActionPolicy {
    LibraryActionPolicy::for_run(&caller, settings)
}

fn app(user: Option<&str>) -> RunCaller {
    RunCaller::App {
        user: user.map(str::to_string),
    }
}

fn unattended(as_user: Option<&str>) -> RunCaller {
    RunCaller::Unattended {
        as_user: as_user.map(str::to_string),
    }
}

fn dashboard() -> RunCaller {
    RunCaller::Dashboard(DashboardAdmin::for_test("root"))
}

/// T-R2x. A dashboard run on default settings (Library actions off, rehearsal on, nobody listed)
/// acts for real on every action and names its admin. Fails without the change because there is
/// no dashboard caller at the base: every run reads `enabled`, `is_allowed` and `dry_run`
/// directly, so on these settings nothing may run and everything rehearses.
#[test]
fn a_dashboard_run_acts_for_real_on_default_settings() {
    let settings = LibraryActionSettings::default();
    let run = policy(dashboard(), &settings);
    assert!(run.may_run());
    assert!(!run.rehearse());
    assert_eq!(run.why(), None);
    for action in LibraryAction::ALL {
        assert!(run.acts_for_real(action), "{action:?}");
    }
    assert_eq!(run.user(), Some("root"));
    assert!(run.from_dashboard());
    assert!(run.roster().is_none());
    assert_eq!(run.shown(), None);
}

/// T-R2x. An app run keeps every gate: the allowed list (trimmed, any case, blank never listed),
/// rehearsal, each action's own switch, and Off answered before NotListed. Fails without the
/// change if `listed` or `on` gave an app caller the dashboard's answer, or `may` skipped the
/// action's switch.
#[test]
fn an_app_run_keeps_every_gate() {
    let rehearsing = saved(true);
    let alice = policy(app(Some("alice")), &rehearsing);
    assert!(alice.may_run());
    assert!(alice.rehearse());
    assert_eq!(alice.may(LibraryAction::WrongSong), Ok(()));
    assert_eq!(
        alice.may(LibraryAction::Delete),
        Err(PolicyWhy::ActionOff(LibraryAction::Delete))
    );
    assert!(!alice.acts_for_real(LibraryAction::WrongSong));
    let real = policy(app(Some("alice")), &saved(false));
    assert!(real.acts_for_real(LibraryAction::WrongSong));
    assert!(!real.acts_for_real(LibraryAction::Delete));
    assert!(policy(app(Some(" bob ")), &rehearsing).listed());
    let carol = policy(app(Some("carol")), &rehearsing);
    assert_eq!(carol.why(), Some(PolicyWhy::NotListed));
    assert!(!policy(app(Some("  ")), &rehearsing).listed());
    assert!(!policy(app(None), &rehearsing).listed());
    let off = LibraryActionSettings {
        enabled: false,
        ..rehearsing.clone()
    };
    assert_eq!(policy(app(Some("carol")), &off).why(), Some(PolicyWhy::Off));
    assert_eq!(alice.user(), Some("alice"));
    assert!(!alice.from_dashboard());
    assert!(alice.roster().is_none());
    assert_eq!(alice.shown(), None);
}

/// T-R2x. An unattended run with no person is listed and has a roster; its keeper is the admin
/// when listed, else the first listed person; one with a person is gated on that person and has
/// no roster. Fails without the change if `roster()` answered for any other caller, or `keeper`
/// differed from `library_review_sweep_worker.rs` `keeper` (the trimmed admin, else the first
/// non-blank name).
#[test]
fn an_unattended_run_names_its_keeper_from_its_roster() {
    let settings = saved(true);
    let sweep = policy(unattended(None), &settings);
    assert!(sweep.listed());
    assert!(sweep.may_run());
    assert!(sweep.rehearse());
    assert_eq!(sweep.user(), None);
    let roster = sweep.roster().expect("a roster");
    assert_eq!(roster.people(), ["alice", "Bob"]);
    assert_eq!(roster.first().as_deref(), Some("alice"));
    assert!(roster.lists(Some("BOB")));
    assert!(!roster.lists(Some("carol")));
    assert_eq!(roster.keeper(Some(" bob ")).as_deref(), Some("bob"));
    assert_eq!(roster.keeper(Some("carol")).as_deref(), Some("alice"));
    assert_eq!(roster.keeper(None).as_deref(), Some("alice"));

    let keeper = policy(unattended(Some("alice")), &settings);
    assert!(keeper.may_run());
    assert_eq!(keeper.user(), Some("alice"));
    assert!(keeper.roster().is_none());
    let carol = policy(unattended(Some("carol")), &settings);
    assert_eq!(carol.why(), Some(PolicyWhy::NotListed));

    let nobody = LibraryActionSettings {
        allowed_users: Vec::new(),
        ..settings.clone()
    };
    let empty = policy(unattended(None), &nobody);
    let roster = empty.roster().expect("a roster");
    assert_eq!(roster.keeper(Some("root")), None);
    assert_eq!(roster.first(), None);
    assert!(roster.people().is_empty());
}

/// T-R2x. A display policy refuses everything, rehearses, and shows the saved values whole (the
/// raw allowed list, every effective action on or off). Fails without the change if `shown()`
/// answered None for `Display`, or a display policy could act.
#[test]
fn a_display_policy_shows_the_saved_values_and_refuses_everything() {
    let settings = saved(false);
    let shown = policy(RunCaller::Display, &settings);
    assert!(!shown.on());
    assert!(!shown.listed());
    assert!(shown.rehearse());
    assert_eq!(shown.why(), Some(PolicyWhy::Off));
    for action in LibraryAction::ALL {
        assert!(!shown.action_on(action), "{action:?}");
    }
    assert_eq!(shown.user(), None);
    assert!(shown.roster().is_none());
    let want = StoredGates {
        on: true,
        rehearsal: false,
        people: vec!["alice".into(), " Bob ".into(), " ".into()],
        actions: settings.effective_actions(),
    };
    assert_eq!(shown.shown(), Some(&want));
}

/// T-R2x. The naming methods answer the same for every caller: they say what is switched on and
/// decide nothing. Fails without the change if a caller's own answer leaked into the names (a
/// dashboard policy naming Delete, which is switched off here).
#[test]
fn every_caller_names_the_same_actions_and_ratings() {
    let settings = saved(true);
    let callers = [
        dashboard(),
        app(Some("carol")),
        unattended(None),
        RunCaller::Display,
    ];
    for caller in callers {
        let run = policy(caller, &settings);
        assert_eq!(run.actions_on(), actions_on(&settings));
        let names: Vec<LibraryAction> = run.actions_on().iter().map(|on| on.action).collect();
        assert!(!names.contains(&LibraryAction::Delete), "{names:?}");
        assert_eq!(run.mapped_ratings(), settings.mapped_ratings());
        assert_eq!(run.rating_action(5), settings.action_for_rating(5));
    }
}

/// T-R2x. The apps' view is the app policy's answer: on, listed, rehearsal and the actions on.
/// Fails without the change if `apps_view` read the saved values instead of the policy (a
/// caller off the list would read `allowed: true`).
#[test]
fn the_apps_view_is_the_app_policys_answer() {
    let settings = saved(true);
    let alice = policy(app(Some("alice")), &settings).apps_view();
    let want = LibraryActionsView {
        enabled: true,
        allowed: true,
        dry_run: true,
        actions: actions_on(&settings),
    };
    assert_eq!(alice, want);
    let carol = policy(app(Some("carol")), &settings).apps_view();
    assert!(!carol.allowed);
}

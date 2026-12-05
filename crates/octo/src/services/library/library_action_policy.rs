//! Who may change the library, and whether a run rehearses: one answer per run, resolved once
//! from the run's caller and the saved Library actions settings, then carried whole to every
//! reader below the run's entry point.

use octo_core::settings::{LibraryAction, LibraryActionDefinition, LibraryActionSettings};
use octo_subsonic::subsonic_response_builder::LibraryActionsView;

use crate::controllers::admin::run_caller::DashboardAdmin;

/// Who started a run.
#[derive(Clone, Debug, PartialEq)]
pub enum RunCaller {
    /// A person signed in on the dashboard. Only `run_caller.rs` makes the token.
    Dashboard(DashboardAdmin),
    /// A music app, or a person's request made from one.
    App { user: Option<String> },
    /// Octo's own timed work: `Some(keeper)` when it changes files.
    Unattended { as_user: Option<String> },
    /// Shows the saved values and acts on nothing.
    Display,
}

/// Why a run may not do something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyWhy {
    /// Library actions are off.
    Off,
    /// The run's person is not on the allowed list.
    NotListed,
    /// This action's own switch is off.
    ActionOff(LibraryAction),
}

/// The saved Library actions values, for showing only.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredGates {
    pub on: bool,
    pub rehearsal: bool,
    /// The allowed list as saved.
    pub people: Vec<String>,
    /// Every effective action, on or off.
    pub actions: Vec<LibraryActionDefinition>,
}

/// Who an unattended run may act for or tell.
#[derive(Clone, Copy, Debug)]
pub struct Roster<'a> {
    settings: &'a LibraryActionSettings,
}

impl Roster<'_> {
    /// The allowed list, trimmed, blanks left out.
    pub fn people(&self) -> Vec<String> {
        allowed_people(self.settings)
    }

    /// The first person on the allowed list.
    pub fn first(&self) -> Option<String> {
        self.people().into_iter().next()
    }

    /// Whether `user` is on the allowed list.
    pub fn lists(&self, user: Option<&str>) -> bool {
        is_listed(self.settings, user)
    }

    /// The Navidrome admin when they are on the allowed list, otherwise the first person on it.
    /// One person, because a library file has no requester to ask instead.
    pub fn keeper(&self, admin: Option<&str>) -> Option<String> {
        if self.lists(admin) {
            return admin.map(|admin| admin.trim().to_string());
        }
        self.first()
    }
}

/// Whether one run may act, and whether it rehearses. Built only by [`LibraryActionPolicy::for_run`].
#[derive(Clone, Debug, PartialEq)]
pub struct LibraryActionPolicy {
    caller: RunCaller,
    settings: LibraryActionSettings,
    shown: Option<StoredGates>,
}

impl LibraryActionPolicy {
    /// The policy of one run, from its caller and one snapshot of the saved settings.
    pub fn for_run(caller: &RunCaller, settings: &LibraryActionSettings) -> Self {
        LibraryActionPolicy {
            caller: caller.clone(),
            settings: settings.clone(),
            shown: matches!(caller, RunCaller::Display).then(|| stored(settings)),
        }
    }

    /// Whether the run may act at all: on, and its person listed.
    pub fn may_run(&self) -> bool {
        self.on() && self.listed()
    }

    /// Whether the run only writes down what it would do.
    pub fn rehearse(&self) -> bool {
        match self.caller {
            RunCaller::Dashboard(_) => false,
            RunCaller::App { .. } | RunCaller::Unattended { .. } => self.settings.dry_run,
            RunCaller::Display => true,
        }
    }

    /// Why the run may not act, Off before NotListed, or None when it may.
    pub fn why(&self) -> Option<PolicyWhy> {
        if !self.on() {
            Some(PolicyWhy::Off)
        } else if !self.listed() {
            Some(PolicyWhy::NotListed)
        } else {
            None
        }
    }

    /// Whether the run may take `action`, or why not.
    pub fn may(&self, action: LibraryAction) -> Result<(), PolicyWhy> {
        match self.why() {
            Some(why) => Err(why),
            None if !self.action_on(action) => Err(PolicyWhy::ActionOff(action)),
            None => Ok(()),
        }
    }

    /// Whether the run takes `action` and changes files doing it.
    pub fn acts_for_real(&self, action: LibraryAction) -> bool {
        self.may(action).is_ok() && !self.rehearse()
    }

    pub fn on(&self) -> bool {
        match self.caller {
            RunCaller::Dashboard(_) => true,
            RunCaller::App { .. } | RunCaller::Unattended { .. } => self.settings.enabled,
            RunCaller::Display => false,
        }
    }

    pub fn listed(&self) -> bool {
        match &self.caller {
            RunCaller::Dashboard(_) | RunCaller::Unattended { as_user: None } => true,
            RunCaller::App { user } => is_listed(&self.settings, user.as_deref()),
            RunCaller::Unattended { as_user } => is_listed(&self.settings, as_user.as_deref()),
            RunCaller::Display => false,
        }
    }

    pub fn action_on(&self, action: LibraryAction) -> bool {
        match self.caller {
            RunCaller::Dashboard(_) => true,
            RunCaller::App { .. } | RunCaller::Unattended { .. } => {
                actions_on(&self.settings).iter().any(|on| on.action == action)
            }
            RunCaller::Display => false,
        }
    }

    /// The person the run acts for, when it names one.
    pub fn user(&self) -> Option<&str> {
        match &self.caller {
            RunCaller::Dashboard(admin) => Some(admin.user()),
            RunCaller::App { user } => user.as_deref(),
            RunCaller::Unattended { as_user } => as_user.as_deref(),
            RunCaller::Display => None,
        }
    }

    pub fn from_dashboard(&self) -> bool {
        matches!(self.caller, RunCaller::Dashboard(_))
    }

    /// The effective actions whose switch is on. Names only; it decides nothing.
    pub fn actions_on(&self) -> Vec<LibraryActionDefinition> {
        actions_on(&self.settings)
    }

    /// The action a star count asks for, or None.
    pub fn rating_action(&self, rating: i32) -> Option<LibraryActionDefinition> {
        rating_action(&self.settings, rating)
    }

    /// The star counts that do something.
    pub fn mapped_ratings(&self) -> Vec<i32> {
        mapped_ratings(&self.settings)
    }

    /// The apps' Library actions answer, from this policy.
    pub fn apps_view(&self) -> LibraryActionsView {
        LibraryActionsView {
            enabled: self.on(),
            allowed: self.listed(),
            dry_run: self.rehearse(),
            actions: self.actions_on(),
        }
    }

    /// Who an unattended run with no person yet may act for. None for every other caller.
    pub fn roster(&self) -> Option<Roster<'_>> {
        match self.caller {
            RunCaller::Unattended { as_user: None } => Some(Roster {
                settings: &self.settings,
            }),
            _ => None,
        }
    }

    /// The saved values, for a policy that only shows them. None for every other caller.
    pub fn shown(&self) -> Option<&StoredGates> {
        self.shown.as_ref()
    }
}

fn stored(settings: &LibraryActionSettings) -> StoredGates {
    StoredGates {
        on: settings.enabled,
        rehearsal: settings.dry_run,
        people: settings.allowed_users.clone(),
        actions: settings.effective_actions(),
    }
}

fn is_listed(settings: &LibraryActionSettings, user: Option<&str>) -> bool {
    settings.is_allowed(user)
}

fn allowed_people(settings: &LibraryActionSettings) -> Vec<String> {
    settings
        .allowed_users
        .iter()
        .map(|user| user.trim())
        .filter(|user| !user.is_empty())
        .map(str::to_string)
        .collect()
}

fn actions_on(settings: &LibraryActionSettings) -> Vec<LibraryActionDefinition> {
    settings
        .effective_actions()
        .into_iter()
        .filter(|action| action.enabled)
        .collect()
}

fn rating_action(settings: &LibraryActionSettings, rating: i32) -> Option<LibraryActionDefinition> {
    settings.action_for_rating(rating)
}

fn mapped_ratings(settings: &LibraryActionSettings) -> Vec<i32> {
    settings.mapped_ratings()
}

#[cfg(test)]
#[path = "library_action_policy_tests.rs"]
mod tests;

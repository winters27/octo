//! A seeded copy of library_action_policy.rs whose settings helper is public.

#[derive(Clone, Copy, Debug)]
pub struct Roster<'a> {
    settings: &'a LibraryActionSettings,
}

impl Roster<'_> {
    pub fn people(&self) -> Vec<String> {
        todo!()
    }

    pub fn first(&self) -> Option<String> {
        todo!()
    }

    pub fn lists(&self, user: Option<&str>) -> bool {
        todo!()
    }

    pub fn keeper(&self, admin: Option<&str>) -> Option<String> {
        todo!()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LibraryActionPolicy {
    caller: RunCaller,
    settings: LibraryActionSettings,
    shown: Option<StoredGates>,
}

impl LibraryActionPolicy {
    pub fn for_run(caller: &RunCaller, settings: &LibraryActionSettings) -> Self {
        todo!()
    }
    pub fn may_run(&self) -> bool {
        todo!()
    }
    pub fn rehearse(&self) -> bool {
        todo!()
    }
    pub fn why(&self) -> Option<PolicyWhy> {
        todo!()
    }
    pub fn may(&self, action: LibraryAction) -> Result<(), PolicyWhy> {
        todo!()
    }
    pub fn acts_for_real(&self, action: LibraryAction) -> bool {
        todo!()
    }
    pub fn on(&self) -> bool {
        todo!()
    }
    pub fn listed(&self) -> bool {
        todo!()
    }
    pub fn action_on(&self, action: LibraryAction) -> bool {
        todo!()
    }
    pub fn user(&self) -> Option<&str> {
        todo!()
    }
    pub fn from_dashboard(&self) -> bool {
        todo!()
    }
    pub fn actions_on(&self) -> Vec<LibraryActionDefinition> {
        todo!()
    }
    pub fn rating_action(&self, rating: i32) -> Option<LibraryActionDefinition> {
        todo!()
    }
    pub fn mapped_ratings(&self) -> Vec<i32> {
        todo!()
    }
    pub fn apps_view(&self) -> LibraryActionsView {
        todo!()
    }
    pub fn roster(&self) -> Option<Roster<'_>> {
        todo!()
    }
    pub fn shown(&self) -> Option<&StoredGates> {
        todo!()
    }
}

pub fn stored(settings: &LibraryActionSettings) -> StoredGates {
    todo!()
}

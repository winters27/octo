//! Seeded hit: a run resolved in a file that is not on the resolver list.
fn f(caller: RunCaller, s: Settings) -> LibraryActionPolicy {
    LibraryActionPolicy::for_run(&caller, &s)
}

use octo_gate_ticket::{GatedMutex, RootHandle, Unlocked};

struct GateKey;

struct Locks {
    placement: GatedMutex<()>,
}

fn bad(unlocked: &Unlocked<Locks, GateKey>) {
    let _handle = RootHandle::spawn(async move {
        let _guard = unlocked.placement.lock(unlocked.loan()).await;
    });
}

fn main() {
    let _ = bad;
}

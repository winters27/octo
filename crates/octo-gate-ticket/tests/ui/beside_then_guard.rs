use octo_gate_ticket::{GatedMutex, RootSignal, Unlocked};

struct GateKey;

struct Locks {
    placement: GatedMutex<()>,
}

async fn bad(unlocked: &mut Unlocked<Locks, GateKey>, sig: &mut RootSignal<u32>) {
    let (_run, beside) = unlocked.beside();
    let _guard = unlocked.placement.lock_owned(unlocked.loan()).await;
    let _ = sig.changed_beside(&beside).await;
}

fn main() {
    let _ = bad;
}

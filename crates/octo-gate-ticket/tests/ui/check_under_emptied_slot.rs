use octo_gate_ticket::{GatedSemaphore, Unlocked};

struct GateKey;

struct Locks {
    download: GatedSemaphore,
}

async fn check_entry(_unlocked: &mut Unlocked<Locks, GateKey>) {}

async fn ok(unlocked: &mut Unlocked<Locks, GateKey>) {
    let mut slot = Some(unlocked.download.acquire_owned(unlocked.loan()).await.unwrap());
    slot = None;
    check_entry(unlocked).await;
}

fn main() {
    let _ = ok;
}

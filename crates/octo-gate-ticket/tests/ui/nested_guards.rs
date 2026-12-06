use octo_gate_ticket::{GatedMutex, GatedRwLock, GatedSemaphore, Unlocked};

struct GateKey;

struct Locks {
    download: GatedSemaphore,
    write: GatedRwLock<()>,
    placement: GatedMutex<()>,
}

async fn check_entry(_unlocked: &mut Unlocked<Locks, GateKey>) {}

async fn ok(unlocked: &mut Unlocked<Locks, GateKey>) {
    let mut permit = Some(unlocked.download.acquire_owned(unlocked.loan()).await.unwrap());
    let share = unlocked.write.read_owned(unlocked.loan()).await;
    let placing = unlocked.placement.lock_owned(unlocked.loan()).await;

    permit = None;
    permit = Some(unlocked.download.acquire_owned(unlocked.loan()).await.unwrap());

    drop(placing);
    drop(share);
    drop(permit);

    check_entry(unlocked).await;
}

fn main() {
    let _ = ok;
}

use octo::services::crash_reports::server_panic::set_thread_name;

fn main() -> anyhow::Result<()> {
    set_thread_name("main");
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("tokio-runtime-worker")
        .on_thread_start(|| set_thread_name("tokio-runtime-worker"))
        .build()?
        .block_on(octo::run())
}

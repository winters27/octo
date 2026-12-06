use octo::services::crash_reports::server_panic::set_thread_name;

fn main() -> anyhow::Result<()> {
    set_thread_name("main");
    octo::runtime::builder().build()?.block_on(octo::run())
}

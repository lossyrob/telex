fn main() {
    if std::env::args_os()
        .skip(1)
        .eq([std::ffi::OsString::from("--version")])
    {
        println!("watcher_process_guard\nbuild {}", telex::install::BUILD_ID);
        return;
    }
    if let Err(error) = telex_watcher::process::guard_main() {
        eprintln!("watcher process guard: {error}");
        std::process::exit(1);
    }
}

//! The helper executable CEF starts for its renderer, GPU and utility processes.

use cef::args::Args;

fn main() {
    let args = Args::new();

    let _sandbox = {
        let mut sandbox = cef::sandbox::Sandbox::new();
        sandbox.initialize(args.as_main_args());
        sandbox
    };

    let Ok(executable) = std::env::current_exe() else {
        std::process::exit(1);
    };
    let loader = cef::library_loader::LibraryLoader::new(&executable, true);
    if !loader.load() {
        eprintln!("could not load the Chromium Embedded Framework");
        std::process::exit(1);
    }
    cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);

    let code = cef::execute_process(
        Some(args.as_main_args()),
        None::<&mut cef::App>,
        std::ptr::null_mut(),
    );
    std::process::exit(code);
}

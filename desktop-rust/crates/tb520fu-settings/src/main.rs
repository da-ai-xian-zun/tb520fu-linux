// SPDX-License-Identifier: MIT
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [] => tb520fu_settings::run("appearance"),
        [flag, page] if flag == "--page" => tb520fu_settings::run(page),
        [flag, path] if flag == "--render-png" => tb520fu_settings::render(path, "settings-home"),
        [flag, path, scene, name] if flag == "--render-png" && scene == "--scene" => {
            tb520fu_settings::render(path, name)
        }
        _ => {
            eprintln!("tb520fu-settings [--page PAGE] [--render-png PATH [--scene NAME]]");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = result {
        eprintln!("tb520fu-settings: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

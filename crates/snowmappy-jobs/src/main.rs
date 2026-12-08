//! Command line of the job manager; also the worker process (`job-run`, started by `start`
//! and `resume`). The desktop app and the MCP server call the same library.

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match snowmappy_jobs::cli(&args) {
        Ok(answer) => {
            println!("{answer}");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::ExitCode::FAILURE
        }
    }
}

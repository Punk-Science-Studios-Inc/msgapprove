use clap::{Parser, ValueEnum, error::ErrorKind};
use serde::{Deserialize, Serialize};
use std::{
    env,
    error::Error,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};
use tiny_http::{Header, Method, Request, Response, Server};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const MAX_DRAFT: u64 = 256 * 1024;
const MAX_FORM: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, ValueEnum)]
enum Kind {
    Commit,
    Mr,
    Pr,
    Comment,
    Email,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Commit => "Commit message",
            Self::Mr => "Merge request",
            Self::Pr => "Pull request",
            Self::Comment => "Comment",
            Self::Email => "Email",
        }
    }

    fn title_label(self) -> &'static str {
        match self {
            Self::Email => "Subject",
            _ => "Title",
        }
    }
}

#[derive(Parser)]
#[command(version, about = "Approve a draft in a local browser")]
struct Args {
    #[arg(long, value_enum)]
    kind: Kind,
    #[arg(long, default_value = "")]
    context: String,
    #[arg(long)]
    title_file: Option<PathBuf>,
    #[arg(long)]
    body_file: PathBuf,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long)]
    json: bool,
    #[arg(long, default_value = "2h", value_parser = humantime::parse_duration)]
    timeout: Duration,
    #[arg(long)]
    no_open: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Approve,
    Reject,
}

#[derive(Deserialize)]
struct Form {
    decision: Decision,
    #[serde(default)]
    title: String,
    body: String,
    #[serde(default)]
    reason: String,
}

#[derive(Serialize)]
struct Outcome {
    approved: bool,
    title: String,
    body: String,
    reason: String,
}

fn normalized_args() -> Vec<OsString> {
    let mut args = env::args_os();
    let mut result = args.next().into_iter().collect::<Vec<_>>();
    let mut value_next = false;
    for arg in args {
        if value_next {
            result.push(arg);
            value_next = false;
            continue;
        }
        let input = arg.to_string_lossy();
        let (option, assignment) = input.split_once('=').unwrap_or((&input, ""));
        let name = option.trim_start_matches('-');
        if matches!(
            name,
            "kind"
                | "context"
                | "title-file"
                | "body-file"
                | "out"
                | "timeout"
                | "json"
                | "no-open"
        ) && option.starts_with('-')
        {
            value_next = !input.contains('=') && !matches!(name, "json" | "no-open");
            if option.starts_with("--") {
                result.push(arg);
            } else if input.contains('=') {
                result.push(format!("--{name}={assignment}").into());
            } else {
                result.push(format!("--{name}").into());
            }
        } else {
            result.push(arg);
        }
    }
    result
}

fn read_draft(path: &Path) -> Result<String> {
    let reader: Box<dyn Read> = if path == Path::new("-") {
        Box::new(io::stdin().lock())
    } else {
        Box::new(fs::File::open(path)?)
    };
    let mut text = String::new();
    reader.take(MAX_DRAFT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_DRAFT {
        return Err("draft exceeds 256 KiB".into());
    }
    Ok(text)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn html(args: &Args, title: &str, body: &str) -> String {
    let title_field = if args.title_file.is_some()
        || matches!(args.kind, Kind::Mr | Kind::Pr | Kind::Email)
    {
        format!(
            "<label for=\"title\">{}</label><textarea id=\"title\" name=\"title\" rows=\"1\">\n{}</textarea>",
            args.kind.title_label(),
            escape(title)
        )
    } else {
        String::new()
    };
    format!(
        include_str!("form.html"),
        heading = args.kind.label(),
        context = escape(&args.context),
        title_field = title_field,
        body = escape(body),
    )
}

fn response(request: Request, status: u16, content_type: &str, message: String) -> Result<()> {
    let mut response = Response::from_string(message).with_status_code(status);
    for (name, value) in [
        ("Content-Type", content_type),
        ("Cache-Control", "no-store"),
        ("Referrer-Policy", "strict-origin"),
        ("X-Content-Type-Options", "nosniff"),
        (
            "Content-Security-Policy",
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
    ] {
        response
            .add_header(Header::from_bytes(name, value).map_err(|_| "invalid response header")?);
    }
    request.respond(response)?;
    Ok(())
}

fn reply(request: Request, status: u16, message: &str) -> Result<()> {
    response(
        request,
        status,
        "text/plain; charset=utf-8",
        message.to_owned(),
    )
}

fn header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv(name))
        .map(|header| header.value.as_str())
}

fn read_form(request: &mut Request) -> std::result::Result<Form, ()> {
    if request
        .body_length()
        .is_some_and(|length| length as u64 > MAX_FORM)
    {
        return Err(());
    }
    let mut bytes = Vec::new();
    request
        .as_reader()
        .take(MAX_FORM + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > MAX_FORM {
        return Err(());
    }
    serde_urlencoded::from_bytes(&bytes).map_err(|_| ())
}

fn browser(url: String) {
    thread::spawn(move || {
        let programs: &[&str] = if cfg!(target_os = "macos") {
            &["brave", "open"]
        } else if cfg!(target_os = "windows") {
            &["brave.exe", "explorer.exe"]
        } else {
            &["brave", "brave-browser", "xdg-open"]
        };
        for program in programs {
            if Command::new(program)
                .arg(&url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
            {
                return;
            }
        }
        eprintln!("Open the approval URL in your browser.");
    });
}

fn approved_text(submitted: &str, original: &str) -> String {
    let normalized = submitted.replace("\r\n", "\n").replace('\r', "\n");
    if normalized == original.replace("\r\n", "\n").replace('\r', "\n") {
        original.to_owned()
    } else {
        normalized
    }
}

fn review(args: &Args, title: &str, body: &str) -> Result<Option<Outcome>> {
    let server = Server::http("127.0.0.1:0")?;
    let address = server.server_addr().to_string();
    let origin = format!("http://{address}");
    let mut random = [0_u8; 32];
    getrandom::fill(&mut random)?;
    let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let route = format!("/{token}");
    let url = format!("{origin}{route}");
    if args.no_open && !args.json {
        println!("{url}");
        io::stdout().flush()?;
    } else {
        eprintln!("{url}");
    }
    if !args.no_open {
        browser(url);
    }

    let started = Instant::now();
    let page = html(args, title, body);
    while let Some(time_left) = args.timeout.checked_sub(started.elapsed()) {
        let Some(mut request) = server.recv_timeout(time_left)? else {
            break;
        };
        if request.url() != route || header(&request, "Host") != Some(address.as_str()) {
            let _ = reply(request, 404, "Not found.");
            continue;
        }
        match request.method() {
            Method::Get => {
                let _ = response(request, 200, "text/html; charset=utf-8", page.clone());
            }
            Method::Post => {
                if header(&request, "Origin").is_some_and(|value| value != origin)
                    || !header(&request, "Content-Type")
                        .is_some_and(|value| value.starts_with("application/x-www-form-urlencoded"))
                {
                    let _ = reply(request, 403, "Request rejected.");
                    continue;
                }
                let Ok(form) = read_form(&mut request) else {
                    let _ = reply(request, 400, "The form is invalid or too large.");
                    continue;
                };
                if started.elapsed() >= args.timeout {
                    let _ = reply(request, 410, "This review expired.");
                    return Ok(None);
                }
                let approved = matches!(form.decision, Decision::Approve);
                let outcome = Outcome {
                    approved,
                    title: approved_text(&form.title, title),
                    body: approved_text(&form.body, body),
                    reason: if approved {
                        String::new()
                    } else {
                        approved_text(&form.reason, "")
                    },
                };
                finish(args, &outcome)?;
                let page = format!(
                    include_str!("done.html"),
                    verdict = if approved { "Approved" } else { "Rejected" },
                    state = if approved { "ok" } else { "no" },
                );
                let _ = response(request, 200, "text/html; charset=utf-8", page);
                return Ok(Some(outcome));
            }
            _ => {
                let _ = reply(request, 405, "Method not allowed.");
            }
        }
    }
    Ok(None)
}

fn finish(args: &Args, outcome: &Outcome) -> Result<()> {
    let output = if args.json {
        let mut bytes = serde_json::to_vec(outcome)?;
        bytes.push(b'\n');
        bytes
    } else if outcome.approved {
        if outcome.title.is_empty() {
            outcome.body.as_bytes().to_vec()
        } else {
            format!("{}\n\n{}", outcome.title, outcome.body).into_bytes()
        }
    } else if outcome.reason.is_empty() {
        b"Rejected.\n".to_vec()
    } else {
        format!("{}\n", outcome.reason).into_bytes()
    };

    if let Some(path) = &args.out
        && outcome.approved
    {
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&output)?;
        file.persist(path)?;
    }
    if args.json || args.out.is_none() || !outcome.approved {
        io::stdout().lock().write_all(&output)?;
    }
    Ok(())
}

fn run(args: &Args) -> Result<u8> {
    if args
        .title_file
        .as_deref()
        .is_some_and(|path| path.as_os_str() == OsStr::new("-"))
    {
        return Err("use a file for --title-file".into());
    }
    let title = args
        .title_file
        .as_deref()
        .map(read_draft)
        .transpose()?
        .unwrap_or_default();
    let body = read_draft(&args.body_file)?;
    match review(args, &title, &body)? {
        Some(outcome) if outcome.approved => Ok(0),
        Some(_) => Ok(1),
        None => {
            eprintln!("Approval timed out.");
            Ok(3)
        }
    }
}

fn main() -> ExitCode {
    let args = match Args::try_parse_from(normalized_args()) {
        Ok(args) => args,
        Err(err) => {
            let code = if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                0
            } else {
                2
            };
            let _ = err.print();
            return ExitCode::from(code);
        }
    };
    match run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("msgapprove: {error}");
            ExitCode::from(2)
        }
    }
}

use std::io::Read;
use std::process::{ Command, Stdio };
use crate::config::Config;
use crate::shell::Environment;
use crate::shell::execute::Status;
use std::cell::RefCell;


pub struct Prompt {
    left: String,
    right: String,
    status: Status,
}

impl Default for Prompt {
    fn default() -> Self {
        Prompt {
            left: "> ".into(),
            right: String::new(),
            status: Status::BuiltIn(true),
        }
    }
}

impl Prompt {
    pub fn set_status(&mut self, status: Status) {
        self.status = status;
    }

    pub fn as_str(&self) -> &str {
        self.left.as_str()
    }

    pub fn right(&self) -> &str {
        self.right.as_str()
    }

    pub fn update(
        &mut self,
        config: &RefCell<Config>,
        env: &RefCell<Environment>,
        size: (u16, u16)
    ) {
        let config = config.borrow();
        let Some(prompt) = &config.prompt
            else {
                return
            };

        let env = env.borrow();
        let status = self.status.code();

        // @width is the width of the terminal, not the space left on the row:
        // a prompt is generated once per command, while the row changes with
        // every keystroke
        let left = run(&prompt.exe, &prompt.args, status, size.0, &env);
        let right = prompt.right.as_ref()
            .and_then(|right| run(&right.exe, &right.args, status, size.0, &env));

        if let Some(left) = left {
            self.left = left;
        }

        if let Some(right) = right {
            self.right = right;
        }
    }
}

fn run(
    exe: &str,
    args: &[String],
    status: i32,
    width: u16,
    env: &Environment
)
    -> Option<String>
{
    let mut cmd = Command::new(exe);
    cmd
        .current_dir(env.pwd())
        .envs(env.map.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    for arg in args {
        match arg.as_str() {
            "@status" => cmd.arg(status.to_string()),
            "@width" => cmd.arg(width.to_string()),
            _ => cmd.arg(arg),
        };
    }

    let mut child = cmd.spawn().ok()?;
    let mut buf = String::new();
    child.stdout.as_mut()?.read_to_string(&mut buf).ok()?;
    child.wait().ok()?;

    while buf.ends_with('\n') {
        buf.pop();
    }

    Some(buf)
}

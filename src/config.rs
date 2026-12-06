use std::ffi::OsStr;
use std::ops::Range;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{ Path, PathBuf };
use std::process::{ Command, Stdio };
use bstr::BString;
use serde::Deserialize;
use crossterm::style::{ Color, Attributes, Attribute };
use crate::util::CowStr;
use crate::shell::env::Environment;
use crate::cache::{ self, Cache };


pub struct Config {
    path: PathBuf,
    pub theme: Theme,
    pub prompt: Option<Prompt>,
    pub complete: Option<Complete>,
    pub alias: AliasMap,
}

#[derive(Deserialize, Default)]
pub struct ConfigFormat<'a> {
    #[serde(default)]
    #[serde(borrow)]
    #[serde(with = "tuple_vec_map")]
    #[serde(rename = "set-env")]
    pub set_env: Vec<(CowStr<'a>, String)>,
    #[serde(default)]
    #[serde(rename = "unset-env")]
    pub unset_env: Vec<CowStr<'a>>,
    #[serde(default)]
    #[serde(rename = "push-path")]
    pub push_path: Vec<CowStr<'a>>,
    #[serde(default)]
    pub theme: Theme,
    #[serde(default)]
    pub prompt: Option<Prompt>,
    #[serde(default)]
    pub complete: Option<Complete>,
    #[serde(default)]
    #[serde(with = "tuple_vec_map")]
    pub alias: Vec<(String, Vec<String>)>,
}

// TODO change color style (like alacritty ?)
#[derive(Deserialize)]
pub struct Theme {
    // background color
    pub selected: Style,
    pub suggest: Style,

    pub exe: Style,
    pub literal: Style,
    pub variable: Style,
    pub escape: Style,
    pub subshell: Style,
    pub single_str: Style,
    pub double_str: Style,
    pub chain: Style,
    pub redirect: Style,
    pub comment: Style,
    pub error: Style,
}

#[derive(Deserialize, Default, Clone, Copy)]
pub struct Style {
    ansi: Option<u8>,
    rgb: Option<[u8; 3]>,
    #[serde(default)]
    bold: bool,
    #[serde(default)]
    dim: bool,
    #[serde(default)]
    underlined: bool
}

impl Style {
    pub fn ansi(ansi: u8) -> Style {
        Style {
            ansi: Some(ansi),
            rgb: None,
            bold: false,
            dim: false,
            underlined: false
        }
    }

    #[allow(dead_code)]
    pub fn rgb(r: u8, g: u8, b: u8) -> Style {
        Style {
            ansi: None,
            rgb: Some([r, g, b]),
            bold: false,
            dim: false,
            underlined: false
        }
    }    

    pub fn color(&self) -> Option<Color> {
        self.rgb.map(|[r, g, b]| Color::Rgb { r, g, b })
            .or_else(|| self.ansi.map(Color::AnsiValue))
    }

    pub fn attr(&self) -> Option<Attributes> {
        let mut attr = Attributes::default();
        if self.bold {
            attr.set(Attribute::Bold);
        }
        if self.dim {
            attr.set(Attribute::Dim);
        }
        if self.underlined {
            attr.set(Attribute::Underlined);
        }
        if attr != Attributes::default() {
            Some(attr)
        } else {
            None
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Theme {
            selected: Style::ansi(251),
            suggest: Style::ansi(240),
        
            exe: Style::ansi(27),
            literal: Style::ansi(33),
            variable: Style::ansi(39),
            escape: Style::ansi(128),
            subshell: Style::ansi(39),
            single_str: Style::ansi(3),
            double_str: Style::ansi(3),
            chain: Style::ansi(39),
            redirect: Style::ansi(39),
            comment: Style::ansi(128),
            error: Style::ansi(9),
        }
    }
}

#[derive(Deserialize)]
pub struct Prompt {
    pub exe: String,
    pub args: Vec<String>,
    /// drawn at the right edge of the input row, hidden when the input reaches it
    #[serde(default)]
    pub right: Option<RightPrompt>,
}

/// a prompt of its own, which has no right hand side
#[derive(Deserialize)]
pub struct RightPrompt {
    pub exe: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Deserialize)]
pub struct Complete {
    pub exe: String,
    pub args: Vec<String>,
}

#[derive(Default)]
pub struct AliasMap {
    list: Vec<String>,
    map: HashMap<BString, Range<usize>>,
}

impl AliasMap {
    pub fn get<'a>(&'a self, exe: &[u8]) -> Option<(&'a String, &'a [String])> {
        let range = self.map.get(exe).cloned()?;
        let args = self.list.get(range)?;
        args.split_first()
    }

    pub fn keys(&self) -> impl ExactSizeIterator<Item = &BString> {
        self.map.keys()
    }
}

impl Config {
    pub fn with_confpath(path: PathBuf) -> Config {
        Config {
            path,
            theme: Default::default(),
            prompt: None,
            complete: None,
            alias: Default::default(),
        }
    }
}

pub fn load(env: &mut Environment, confpath: &Path)
    -> anyhow::Result<Config>
{
    let buf;
    let config = if confpath.exists() {
        let child = Command::new(confpath)
            .current_dir(env.pwd())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;

        let output = child.wait_with_output()?;

        if !output.status.success() {
            anyhow::bail!("build config failed: {}", output.status);
        }

        buf = output.stdout;
        serde_json::from_slice(&buf)?
    } else {
        ConfigFormat::default()
    };

    for (key, val) in config.set_env {
        env.set(OsStr::new(key.as_ref()), val.into());
    }

    for key in config.unset_env {
        env.unset(OsStr::new(key.as_ref()));
    }

    for path in config.push_path {
        env.push_path(Path::new(path.as_ref()))?;
    }

    let aliasmap = {
        let mut list = Vec::new();
        let mut map = HashMap::with_capacity(config.alias.len());

        for (k, v) in config.alias {
            if v.is_empty() {
                continue
            }
            
            let start = list.len();
            list.extend(v);
            let end = list.len();
            map.insert(k.into(), start..end);
        }

        list.shrink_to_fit();
        map.shrink_to_fit();

        AliasMap { list, map }
    };

    env.shrink_to_fit();    

    Ok(Config {
        path: confpath.into(),
        theme: config.theme,
        prompt: config.prompt,
        complete: config.complete,
        alias: aliasmap,
    })
}

pub fn reload(
    env: &RefCell<Environment>,
    config: &RefCell<Config>,
    cache: &RefCell<Cache>
)
    -> anyhow::Result<()>
{
    use std::{ fs, env };

    let mut env = env.borrow_mut();
    let mut config = config.borrow_mut();
    let mut cache = cache.borrow_mut();
    
    env.map = env::vars_os().collect();
    env.map.sort_by(|(x, _), (y, _)| x.cmp(y));

    *config = load(&mut env, &config.path)?;

    // only the exe set needs rebuilding; keep other caches (e.g. the
    // neural daemon's model and stats)
    let _ = fs::remove_file(env.projdir.cache_dir().join("exeset.fst"));
    *cache = cache::load(&config, &env)?;

    Ok(())
}

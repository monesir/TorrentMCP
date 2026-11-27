//! Settings shared by the installer, provider clients and playback.
use crate::SearchError;
use dialoguer::{Password, Select};
use serde_json::{Map, Value, json};
use std::{
    fs,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
};

pub const PROVIDERS: [&str; 8] = [
    "none",
    "torbox",
    "realdebrid",
    "alldebrid",
    "offcloud",
    "premiumize",
    "debridlink",
    "easydebrid",
];
pub const PLAYERS: [&str; 4] = ["mpc", "mpv", "vlc", "potplayer"];
pub const DOWNLOADERS: [&str; 3] = ["aria2", "idm", "fdm"];

#[derive(Default)]
pub struct Options {
    pub provider: Option<String>,
    pub player: Option<String>,
    pub downloader: Option<String>,
    pub key_stdin: bool,
}

fn settings_directory() -> Result<PathBuf, SearchError> {
    if let Some(directory) = std::env::var_os("TORRENTX_CONFIG_DIR") {
        return Ok(directory.into());
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .ok_or_else(|| SearchError::Runtime("Cannot find the home directory".into()))?;
    Ok(home.join(".gemini/config"))
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn parse(data: &[u8], name: &str) -> Result<Map<String, Value>, SearchError> {
    let body = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    serde_json::from_slice(body).map_err(|_| {
        SearchError::InvalidRequest(format!(
            "{name} must contain a JSON object; original preserved"
        ))
    })
}

struct Profile {
    original: Option<Vec<u8>>,
    data: Map<String, Value>,
}

impl Profile {
    fn load(directory: &Path) -> Result<Self, SearchError> {
        let original = read_optional(&directory.join("debrid.json"))?;
        let data = match &original {
            Some(data) => parse(data, "debrid.json")?,
            None => match read_optional(&directory.join("realdebrid.json"))? {
                Some(legacy) => {
                    let legacy = parse(&legacy, "realdebrid.json")?;
                    let mut migrated = Map::new();
                    migrated.insert("default_service".into(), json!("realdebrid"));
                    if let Some(key) = legacy.get("api_key") {
                        migrated.insert("services".into(), json!({"realdebrid": {"api_key": key}}));
                    }
                    for name in [
                        "idm_path",
                        "fdm_path",
                        "default_downloader",
                        "default_player",
                    ] {
                        if let Some(value) = legacy.get(name) {
                            migrated.insert(name.into(), value.clone());
                        }
                    }
                    migrated
                }
                None => Map::new(),
            },
        };
        Ok(Self { original, data })
    }

    fn set_key(&mut self, provider: &str, key: &str) -> Result<(), SearchError> {
        let invalid = || {
            SearchError::InvalidRequest(
                "Invalid debrid.json services section; original preserved".into(),
            )
        };
        let services = self.data.entry("services").or_insert_with(|| json!({}));
        let services = services.as_object_mut().ok_or_else(invalid)?;
        let service = services.entry(provider).or_insert_with(|| json!({}));
        service
            .as_object_mut()
            .ok_or_else(invalid)?
            .insert("api_key".into(), json!(key));
        Ok(())
    }

    fn save(&self, directory: &Path) -> Result<(), SearchError> {
        fs::create_dir_all(directory)?;
        let path = directory.join("debrid.json");
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer_pretty(&mut temporary, &self.data)?;
        temporary.write_all(b"\n")?;
        temporary.as_file().sync_all()?;
        if read_optional(&path)? != self.original {
            return Err(SearchError::Runtime(
                "debrid.json changed during setup; run setup again".into(),
            ));
        }
        temporary.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

fn choose(prompt: &str, values: &[&str]) -> Result<Option<String>, SearchError> {
    let entries: Vec<_> = std::iter::once("Keep current setting")
        .chain(values.iter().copied())
        .collect();
    let index = Select::new()
        .with_prompt(prompt)
        .items(&entries)
        .default(0)
        .interact_opt()
        .map_err(io::Error::from)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::Interrupted, "Media setup cancelled"))?;
    Ok(index.checked_sub(1).map(|index| values[index].to_owned()))
}

fn checked_key(input: &str) -> Result<&str, SearchError> {
    let key = input.trim();
    if key.is_empty()
        || key.len() > 4096
        || key.chars().any(char::is_whitespace)
        || key.chars().any(char::is_control)
    {
        return Err(SearchError::InvalidRequest(
            "Supply one nonempty provider key".into(),
        ));
    }
    Ok(key)
}

pub fn configure(mut options: Options) -> Result<u8, SearchError> {
    let directory = settings_directory()?;
    let mut profile = Profile::load(&directory)?;
    let before = profile.data.clone();
    let interactive =
        options.provider.is_none() && options.player.is_none() && options.downloader.is_none();
    let mut key = None;
    if interactive {
        if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
            return Err(SearchError::InvalidRequest(
                "Use an interactive terminal or supply --provider, --player or --downloader".into(),
            ));
        }
        options.provider = choose("Preferred debrid provider", &PROVIDERS)?;
        options.player = choose("Preferred player", &PLAYERS)?;
        options.downloader = choose("Preferred direct-link downloader", &DOWNLOADERS)?;
        let selected = options
            .provider
            .as_deref()
            .or_else(|| profile.data.get("default_service").and_then(Value::as_str));
        if let Some(provider) = selected.filter(|name| *name != "none" && PROVIDERS.contains(name))
        {
            let entered = Password::new()
                .with_prompt(format!("{provider} API key (Enter keeps the saved key)"))
                .allow_empty_password(true)
                .interact()
                .map_err(io::Error::from)?;
            if !entered.is_empty() {
                key = Some((provider.to_owned(), entered));
            }
        }
    } else if options.key_stdin {
        let provider = options
            .provider
            .as_deref()
            .filter(|value| *value != "none")
            .ok_or_else(|| {
                SearchError::InvalidRequest("--key-stdin requires a debrid provider".into())
            })?;
        if io::stdin().is_terminal() {
            return Err(SearchError::InvalidRequest(
                "Pipe the key to stdin or use interactive setup --media".into(),
            ));
        }
        let mut entered = String::new();
        io::stdin()
            .take(4099)
            .read_to_string(&mut entered)
            .map_err(|_| SearchError::InvalidRequest("Could not read the key from stdin".into()))?;
        if entered.len() > 4098 {
            return Err(SearchError::InvalidRequest(
                "Provider key is too long".into(),
            ));
        }
        key = Some((provider.to_owned(), entered));
    }
    if let Some((provider, key)) = key {
        profile.set_key(&provider, checked_key(&key)?)?;
    }
    for (name, choice) in [
        ("default_service", options.provider),
        ("default_player", options.player),
        ("default_downloader", options.downloader),
    ] {
        if let Some(value) = choice {
            profile.data.insert(name.into(), json!(value));
        }
    }
    if profile.data != before {
        profile.save(&directory)?;
        eprintln!("Media settings saved.");
    } else {
        eprintln!("Media settings already match.");
    }
    Ok(0)
}

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Project {
    pub remote: String,
    pub branch: String,
    pub selection: Vec<String>,
    pub last_by: Option<String>,
    pub last_at: Option<String>,
    pub last_commit: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Ancienne position du bouton (avant 1.1.3), par rapport au coin haut-gauche de Claude :
    /// convertie en `pane_offset` dès que la zone de la discussion est connue.
    pub offset: Option<(i32, i32)>,
    /// Position du bouton, en pixels : par rapport au bord gauche de la zone de la discussion
    /// (il suit la liste des discussions quand on l'ouvre ou la ferme) et au haut de Claude.
    pub pane_offset: Option<(i32, i32)>,
    /// Position du bouton depuis 1.1.7 : décalage depuis le bord droit de la discussion
    /// (suit le panneau de droite quand il s'ouvre ou se ferme).
    pub right_offset: Option<(i32, i32)>,
    pub projects: HashMap<String, Project>,
    /// GitPush.exe installé par l'installateur intégré.
    pub install_path: Option<String>,
    /// Dossier choisi à la main pour une conversation (clé : son dossier de travail d'origine).
    pub folders: HashMap<String, String>,
    /// Dossiers retirés à la main de la liste d'une conversation (même clé).
    pub hidden: HashMap<String, Vec<String>>,
}

/// Réglages : `config.json` du dossier de données de l'extension. Ceux d'avant la 1.1
/// (`%APPDATA%\GitPush\config.json`) sont repris la première fois.
fn config_path() -> PathBuf {
    let path = crate::data_dir().join("config.json");
    if !path.exists() {
        let old = Path::new(&std::env::var("APPDATA").unwrap_or_default()).join("GitPush").join("config.json");
        if old.exists() {
            let _ = fs::copy(&old, &path);
        }
    }
    path
}

impl Config {
    pub fn load() -> Config {
        fs::read_to_string(config_path())
            .ok()
            .and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = config_path();
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, text);
        }
    }
}

#[derive(Clone)]
pub struct Conversation {
    pub title: String,
    /// Dossier de travail d'origine de la session : clé du dossier choisi dans la config.
    pub key: String,
    /// Dossiers du projet : ceux de la conversation (dossier de travail et dossiers ajoutés),
    /// sans le dossier temporaire vide que Claude crée pour une conversation sans dossier.
    pub folders: Vec<String>,
    /// Dossier poussé : celui choisi dans GitPush, sinon le premier de `folders`.
    pub cwd: String,
}

impl Conversation {
    pub fn label(&self) -> String {
        format!("{}  —  {}", self.title, folder_name(&self.cwd))
    }

    fn new(title: String, cwd: String, id: Option<String>, extra: Vec<String>, chosen: &Config) -> Conversation {
        // Choix propres à chaque conversation (plusieurs peuvent partager un dossier parent).
        // Repli sur l’ancienne clé (le dossier) seulement quand ce dossier est lui-même un dépôt.
        let key = id.unwrap_or_else(|| cwd.clone());
        let legacy = (key != cwd && Path::new(&cwd).join(".git").exists()).then(|| cwd.clone());
        let is_scratch = |p: &str| p.contains("scratch-workspaces") || p.contains("side-session-notes");
        let hidden = chosen.hidden.get(&key).or_else(|| legacy.as_ref().and_then(|l| chosen.hidden.get(l))).cloned().unwrap_or_default();
        let is_hidden = |p: &str| hidden.iter().any(|h| h.eq_ignore_ascii_case(p));
        let mut folders: Vec<String> = Vec::new();
        for f in std::iter::once(cwd.clone()).chain(extra) {
            if !is_scratch(&f) && !is_hidden(&f) && Path::new(&f).is_dir() && !folders.iter().any(|x| x.eq_ignore_ascii_case(&f)) {
                folders.push(f);
            }
        }
        // Session ouverte sur un dossier qui n'est pas un dépôt (un dossier parent, par exemple) :
        // les dépôts où elle a travaillé passent devant, le plus récemment poussé en premier.
        if !Path::new(&cwd).join(".git").exists() {
            folders.sort_by_cached_key(|f| std::cmp::Reverse(last_push(f)));
        }
        let mut current = folders.first().cloned().unwrap_or_else(|| cwd.clone());
        let picked = chosen.folders.get(&key).or_else(|| legacy.as_ref().and_then(|l| chosen.folders.get(l)));
        if let Some(c) = picked.filter(|c| Path::new(c).is_dir()) {
            if !folders.iter().any(|x| x.eq_ignore_ascii_case(c)) {
                folders.push(c.clone());
            }
            current = c.clone();
        }
        Conversation { title, key, folders, cwd: current }
    }
}

/// Conversations, celle affichée dans Claude en premier : d'abord les sessions de l'app
/// desktop (triées par `lastFocusedAt`), puis les .jsonl de Claude Code en complément.
pub fn recent_conversations(count: usize) -> Vec<Conversation> {
    let chosen = Config::load();
    let transcripts = transcript_index();
    let mut list = desktop_sessions(count, &transcripts, &chosen);
    for c in jsonl_conversations(count, &transcripts, &chosen) {
        if list.len() >= count {
            break;
        }
        if !list.iter().any(|d| d.key.eq_ignore_ascii_case(&c.key)) {
            list.push(c);
        }
    }
    list
}

/// Transcriptions .jsonl de Claude Code (~/.claude/projects/*/<id>.jsonl), par id de session.
fn transcript_index() -> HashMap<String, (SystemTime, PathBuf)> {
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let mut index = HashMap::new();
    for dir in fs::read_dir(Path::new(&home).join(".claude").join("projects")).into_iter().flatten().flatten() {
        for e in fs::read_dir(dir.path()).into_iter().flatten().flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "jsonl").unwrap_or(false) {
                if let (Some(id), Ok(m)) = (p.file_stem(), e.metadata().and_then(|m| m.modified())) {
                    index.insert(id.to_string_lossy().to_string(), (m, p.clone()));
                }
            }
        }
    }
    index
}

/// Autres dossiers de la conversation, d'après sa transcription : ceux ajoutés à la session
/// (« additionalWorkingDirectories »), puis les projets où Claude a écrit des fichiers
/// (dossier contenant le .git le plus proche, sinon le dossier du fichier), les plus fréquents d'abord.
/// `whole` : session ouverte sur un dossier qui n'est pas un dépôt (un dossier parent) ; on lit
/// alors toute la transcription et on ne garde que les dépôts, pour n'en oublier aucun.
fn extra_dirs(transcript: &Path, whole: bool) -> Vec<String> {
    let (head, tail) = if whole {
        (String::new(), fs::read(transcript).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default())
    } else {
        (chunk(transcript, 0, 256 * 1024), chunk_tail(transcript, 512 * 1024))
    };
    let added_rx = Regex::new(r#""additionalWorkingDirectories":(\[[^\]]*\])"#).unwrap();
    let find = |text: &str| added_rx.captures_iter(text).last().and_then(|c| serde_json::from_str::<Vec<String>>(&c[1]).ok());
    let mut dirs = find(&tail).or_else(|| find(&head)).unwrap_or_default();

    let file_rx = Regex::new(r#""file_path":"((?:[^"\\]|\\.)*)""#).unwrap();
    let mut roots: HashMap<String, Option<String>> = HashMap::new();
    let mut counts: Vec<(String, usize)> = Vec::new();
    for c in file_rx.captures_iter(&head).chain(file_rx.captures_iter(&tail)) {
        let Ok(file) = serde_json::from_str::<String>(&format!("\"{}\"", &c[1])) else { continue };
        let lower = file.to_lowercase();
        if lower.contains("\\appdata\\") || lower.contains("\\.claude\\") {
            continue;
        }
        let Some(parent) = Path::new(&file).parent() else { continue };
        let root = roots
            .entry(parent.to_string_lossy().to_lowercase())
            .or_insert_with(|| match parent.ancestors().find(|a| a.join(".git").exists()) {
                Some(r) => Some(r.to_string_lossy().to_string()),
                None if whole => None,
                None => Some(parent.to_string_lossy().to_string()),
            })
            .clone();
        let Some(root) = root else { continue };
        match counts.iter_mut().find(|(d, _)| d.eq_ignore_ascii_case(&root)) {
            Some((_, n)) => *n += 1,
            None => counts.push((root, 1)),
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1));
    dirs.extend(counts.into_iter().take(if whole { 8 } else { 3 }).map(|(d, _)| d));
    dirs
}

/// L'app desktop garde une fiche par session :
/// %LOCALAPPDATA%\Claude-Data\<profil>\claude-code-sessions\<compte>\<org>\local_<id>.json,
/// avec `lastFocusedAt` mis à jour quand la conversation est affichée.
fn desktop_sessions(
    count: usize,
    transcripts: &HashMap<String, (SystemTime, PathBuf)>,
    chosen: &Config,
) -> Vec<Conversation> {
    let mut roots = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if let Ok(profiles) = fs::read_dir(Path::new(&local).join("Claude-Data")) {
            roots.extend(profiles.flatten().map(|p| p.path().join("claude-code-sessions")));
        }
    }
    if let Ok(roaming) = std::env::var("APPDATA") {
        roots.push(Path::new(&roaming).join("Claude").join("claude-code-sessions"));
    }
    let field = |name: &str| Regex::new(&format!(r#""{name}":("(?:[^"\\]|\\.)*"|[0-9]+|true|false)"#)).unwrap();
    let (cwd_rx, title_rx, focus_rx, activity_rx, archived_rx, cli_rx) = (
        field("cwd"),
        field("title"),
        field("lastFocusedAt"),
        field("lastActivityAt"),
        field("isArchived"),
        field("cliSessionId"),
    );
    let mut found: Vec<(u64, String, String, Option<String>, Option<PathBuf>)> = Vec::new();
    for root in roots {
        for account in fs::read_dir(&root).into_iter().flatten().flatten() {
            for org in fs::read_dir(account.path()).into_iter().flatten().flatten() {
                for e in fs::read_dir(org.path()).into_iter().flatten().flatten() {
                    let path = e.path();
                    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    if !name.starts_with("local_") || !name.ends_with(".json") {
                        continue;
                    }
                    let head = chunk(&path, 0, 16 * 1024);
                    let get = |rx: &Regex| rx.captures(&head).and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
                    let text = |rx: &Regex| get(rx).and_then(|raw| serde_json::from_str::<String>(&raw).ok());
                    if get(&archived_rx).as_deref() == Some("true") {
                        continue;
                    }
                    let Some(cwd) = text(&cwd_rx) else { continue };
                    if !Path::new(&cwd).is_dir() {
                        continue;
                    }
                    let focus = get(&focus_rx).or_else(|| get(&activity_rx)).and_then(|n| n.parse().ok()).unwrap_or(0);
                    let title = text(&title_rx).filter(|t| !t.is_empty()).unwrap_or_else(|| folder_name(&cwd));
                    let id = text(&cli_rx).filter(|i| !i.is_empty());
                    let transcript = id.as_ref().and_then(|id| transcripts.get(id)).map(|(_, p)| p.clone());
                    found.push((focus, title, cwd, id, transcript));
                }
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found
        .into_iter()
        .take(count)
        .map(|(_, title, cwd, id, transcript)| {
            let whole = !Path::new(&cwd).join(".git").exists();
            let extra = transcript.map(|t| extra_dirs(&t, whole)).unwrap_or_default();
            Conversation::new(title, cwd, id, extra, chosen)
        })
        .collect()
}

/// Date du dernier échange avec GitHub (push ou fetch) d'un dépôt ; `None` hors dépôt.
fn last_push(dir: &str) -> Option<SystemTime> {
    let git = Path::new(dir).join(".git");
    if !git.exists() {
        return None;
    }
    let mut stack = vec![git.join("logs").join("refs").join("remotes")];
    let mut latest = fs::metadata(git.join("logs").join("HEAD")).and_then(|m| m.modified()).ok();
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                stack.push(e.path());
            } else if let Ok(t) = m.modified() {
                latest = latest.max(Some(t));
            }
        }
    }
    latest.or(Some(SystemTime::UNIX_EPOCH))
}

fn folder_name(cwd: &str) -> String {
    Path::new(cwd).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default()
}

/// Les conversations Claude Code sont des fichiers .jsonl sous ~/.claude/projects ;
/// la plus récemment écrite est celle où l'on vient de discuter.
fn jsonl_conversations(
    count: usize,
    transcripts: &HashMap<String, (SystemTime, PathBuf)>,
    chosen: &Config,
) -> Vec<Conversation> {
    let mut files: Vec<(SystemTime, PathBuf)> = transcripts.values().cloned().collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let cwd_rx = Regex::new(r#""cwd":"((?:[^"\\]|\\.)*)""#).unwrap();
    let title_rx = Regex::new(r#""customTitle":"((?:[^"\\]|\\.)*)""#).unwrap();
    let mut list = Vec::new();
    for (_, path) in files.into_iter().take(count * 3) {
        let head = chunk(&path, 0, 128 * 1024);
        let tail = chunk_tail(&path, 512 * 1024);
        let cwd = last_match(&cwd_rx, &tail).or_else(|| last_match(&cwd_rx, &head));
        let Some(cwd) = cwd else { continue };
        if !Path::new(&cwd).is_dir() {
            continue;
        }
        let title = last_match(&title_rx, &tail)
            .or_else(|| last_match(&title_rx, &head))
            .unwrap_or_else(|| Path::new(&cwd).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default());
        let id = path.file_stem().map(|s| s.to_string_lossy().to_string());
        let whole = !Path::new(&cwd).join(".git").exists();
        list.push(Conversation::new(title, cwd.clone(), id, extra_dirs(&path, whole), chosen));
        if list.len() >= count {
            break;
        }
    }
    list
}

fn chunk(path: &Path, start: u64, size: usize) -> String {
    let Ok(mut f) = fs::File::open(path) else { return String::new() };
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::with_capacity(size);
    let _ = f.take(size as u64).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn chunk_tail(path: &Path, size: u64) -> String {
    let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    chunk(path, len.saturating_sub(size), size as usize)
}

fn last_match(rx: &Regex, text: &str) -> Option<String> {
    let raw = rx.captures_iter(text).last()?.get(1)?.as_str().to_string();
    serde_json::from_str::<String>(&format!("\"{raw}\"")).ok()
}

pub struct Run {
    pub ok: bool,
    pub out: String,
    pub err: String,
}

impl Run {
    pub fn last(&self) -> String {
        let text = if self.err.trim().is_empty() { &self.out } else { &self.err };
        let lines: Vec<&str> = text.trim().lines().collect();
        lines[lines.len().saturating_sub(3)..].join(" ")
    }
}

pub fn run(exe: &str, cwd: &str, timeout: Duration, args: &[&str]) -> Run {
    let child = Command::new(exe)
        .args(args)
        .current_dir(if cwd.is_empty() { "." } else { cwd })
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return Run { ok: false, out: String::new(), err: format!("{exe} introuvable ({e})") },
    };
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let to = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = so.read_to_end(&mut s);
        s
    });
    let te = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = se.read_to_end(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(_) => break None,
        }
    };
    let out = String::from_utf8_lossy(&to.join().unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&te.join().unwrap_or_default()).into_owned();
    match status {
        Some(s) => Run { ok: s.success(), out, err },
        None => Run { ok: false, out, err: format!("{exe} : délai dépassé") },
    }
}

pub fn git(cwd: &str, args: &[&str]) -> Run {
    let mut all = vec!["-c", "core.quotePath=false"];
    all.extend_from_slice(args);
    run("git", cwd, Duration::from_secs(120), &all)
}

pub fn lines(text: &str) -> Vec<String> {
    text.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()
}

// ---- Sélection : chemins relatifs avec « / » ; un dossier coché couvre tout son contenu.

#[derive(Clone, Copy, PartialEq)]
pub enum Check {
    Off,
    On,
    Partial,
}

#[derive(Clone)]
pub struct Entry {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
}

pub fn is_under(p: &str, dir: &str) -> bool {
    p.len() > dir.len() + 1 && p.starts_with(dir) && p.as_bytes()[dir.len()] == b'/'
}

pub fn parent(p: &str) -> &str {
    p.rfind('/').map(|i| &p[..i]).unwrap_or("")
}

pub fn check(sel: &[String], path: &str) -> Check {
    if sel.iter().any(|s| s == path || is_under(path, s)) {
        Check::On
    } else if sel.iter().any(|s| is_under(s, path)) {
        Check::Partial
    } else {
        Check::Off
    }
}

pub fn full(cwd: &str, rel: &str) -> PathBuf {
    if rel.is_empty() {
        PathBuf::from(cwd)
    } else {
        Path::new(cwd).join(rel.replace('/', "\\"))
    }
}

pub fn list_dir(cwd: &str, dir: &str) -> Vec<Entry> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    if let Ok(rd) = fs::read_dir(full(cwd, dir)) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name == ".git" {
                continue;
            }
            let path = if dir.is_empty() { name.clone() } else { format!("{dir}/{name}") };
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir { &mut dirs } else { &mut files }.push(Entry { path, name, is_dir });
        }
    }
    dirs.sort_by_key(|e| e.name.to_lowercase());
    files.sort_by_key(|e| e.name.to_lowercase());
    dirs.extend(files);
    dirs
}

pub fn ignored(cwd: &str) -> HashSet<String> {
    let r = git(cwd, &["ls-files", "--others", "--ignored", "--exclude-standard", "--directory"]);
    if !r.ok {
        return HashSet::new();
    }
    lines(&r.out).into_iter().map(|s| s.trim_end_matches('/').to_string()).collect()
}

pub fn toggle(cwd: &str, sel: &[String], path: &str, ign: &HashSet<String>) -> Vec<String> {
    if check(sel, path) != Check::On {
        let mut next: Vec<String> = sel.iter().filter(|s| !is_under(s, path)).cloned().collect();
        next.push(path.to_string());
        return normalize(cwd, next, ign);
    }
    let ancestor = sel.iter().find(|s| *s == path || is_under(path, s)).cloned().unwrap();
    let mut next: Vec<String> = sel.iter().filter(|s| **s != ancestor).cloned().collect();
    // Décocher un élément d'un dossier coché : on garde ses frères et sœurs.
    let mut dir = path.to_string();
    while dir != ancestor {
        let up = parent(&dir).to_string();
        next.extend(list_dir(cwd, &up).into_iter().map(|e| e.path).filter(|p| *p != dir));
        dir = up;
    }
    normalize(cwd, next, ign)
}

/// Un dossier dont tout le contenu (hors fichiers ignorés par git) est coché devient le dossier lui-même.
pub fn normalize(cwd: &str, sel: Vec<String>, ign: &HashSet<String>) -> Vec<String> {
    let mut set: Vec<String> = sel;
    let mut dirs: Vec<String> = Vec::new();
    for s in &set {
        let mut d = parent(s).to_string();
        while !d.is_empty() {
            if !dirs.contains(&d) {
                dirs.push(d.clone());
            }
            d = parent(&d).to_string();
        }
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
    for dir in dirs {
        let covered = |set: &Vec<String>, p: &str| set.iter().any(|s| s == p || is_under(p, s));
        if covered(&set, &dir) {
            continue;
        }
        let children: Vec<Entry> = list_dir(cwd, &dir).into_iter().filter(|c| !ign.contains(&c.path)).collect();
        if !children.is_empty() && children.iter().all(|c| covered(&set, &c.path)) {
            set.retain(|s| !is_under(s, &dir));
            set.push(dir);
        }
    }
    set.sort();
    set.dedup();
    set
}

// ---- Git

/// Config du projet ; si le dernier commit poussé n'est pas le nôtre (Claude ou un autre
/// outil a poussé), on pré-coche ce que git suit.
pub fn load_project(cfg: &mut Config, cwd: &str) -> Project {
    let mut p = cfg.projects.get(cwd).cloned().unwrap_or_default();
    if p.branch.is_empty() {
        p.branch = "main".into();
    }
    if !Path::new(cwd).join(".git").exists() {
        return p;
    }
    if p.remote.is_empty() {
        let r = git(cwd, &["remote", "get-url", "origin"]);
        if r.ok {
            p.remote = r.out.trim().into();
        }
        let b = git(cwd, &["branch", "--show-current"]);
        if b.ok && !b.out.trim().is_empty() {
            p.branch = b.out.trim().into();
        }
    }
    let head = git(cwd, &["rev-parse", "HEAD"]);
    let up = git(cwd, &["rev-parse", "@{u}"]);
    let head_id = head.out.trim().to_string();
    if head.ok && up.ok && head_id == up.out.trim() && p.last_commit.as_deref() != Some(head_id.as_str()) {
        let files = lines(&git(cwd, &["ls-files"]).out);
        let body = git(cwd, &["log", "-1", "--format=%B"]).out;
        p.selection = normalize(cwd, files, &ignored(cwd));
        p.last_by = Some(if body.to_lowercase().contains("claude") { "Claude".into() } else { "un autre outil".into() });
        p.last_at = Some(git(cwd, &["log", "-1", "--format=%cI"]).out.trim().into());
        p.last_commit = Some(head_id);
        let b = git(cwd, &["branch", "--show-current"]);
        if b.ok && !b.out.trim().is_empty() {
            p.branch = b.out.trim().into();
        }
        cfg.projects.insert(cwd.into(), p.clone());
        cfg.save();
    }
    p
}

fn ensure_identity(cwd: &str) {
    if !git(cwd, &["config", "user.email"]).out.trim().is_empty() {
        return;
    }
    let me = run("gh", cwd, Duration::from_secs(30), &["api", "user", "-q", ".id,.login"]);
    let parts = lines(&me.out);
    if me.ok && parts.len() == 2 {
        git(cwd, &["config", "user.name", &parts[1]]);
        git(cwd, &["config", "user.email", &format!("{}+{}@users.noreply.github.com", parts[0], parts[1])]);
    }
}

pub struct PushResult {
    pub ok: bool,
    pub message: String,
    pub can_force: bool,
    pub commit: Option<String>,
}

pub fn push(cwd: &str, remote: &str, branch: &str, selection: &[String], message: &str, force: bool) -> PushResult {
    let fail = |m: String, can_force: bool| PushResult { ok: false, message: m, can_force, commit: None };
    let sel: Vec<&String> = selection.iter().filter(|s| full(cwd, s).exists()).collect();
    if remote.trim().is_empty() {
        return fail("Aucun dépôt choisi.".into(), false);
    }
    if sel.is_empty() {
        return fail("Aucun fichier coché.".into(), false);
    }
    let branch = if branch.trim().is_empty() { "main" } else { branch.trim() };

    if !Path::new(cwd).join(".git").exists() {
        let r = git(cwd, &["init", "-q", "-b", branch]);
        if !r.ok {
            return fail(format!("Échec (git init) : {}", r.last()), false);
        }
    }
    let current = git(cwd, &["remote", "get-url", "origin"]);
    if !current.ok {
        git(cwd, &["remote", "add", "origin", remote]);
    } else if current.out.trim() != remote {
        git(cwd, &["remote", "set-url", "origin", remote]);
    }

    // On se place sur la branche sans toucher aux fichiers, puis on part de l'état distant :
    // le push est une simple avance et le dépôt reçoit exactement les éléments cochés.
    git(cwd, &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")]);
    let has_remote = git(cwd, &["fetch", "-q", "origin", branch]).ok;
    if has_remote {
        git(cwd, &["reset", "-q", &format!("origin/{branch}")]);
    }
    git(cwd, &["rm", "-r", "-q", "--cached", "--ignore-unmatch", "--", "."]);
    let list = std::env::temp_dir().join(format!("gitpush-{}.txt", std::process::id()));
    let _ = fs::write(&list, sel.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n") + "\n");
    let added = git(cwd, &["add", "-A", &format!("--pathspec-from-file={}", list.display())]);
    let _ = fs::remove_file(&list);
    if !added.ok {
        return fail(format!("Échec (git add) : {}", added.last()), false);
    }
    let has_changes = !git(cwd, &["diff", "--cached", "--quiet"]).ok;
    let has_head = git(cwd, &["rev-parse", "-q", "--verify", "HEAD"]).ok;
    let head = || Some(git(cwd, &["rev-parse", "HEAD"]).out.trim().to_string());
    if !has_changes && has_remote {
        return PushResult { ok: true, message: format!("Déjà à jour sur {branch}."), can_force: false, commit: head() };
    }
    if has_changes || !has_head {
        ensure_identity(cwd);
        let msg = if message.trim().is_empty() { "Mise à jour depuis GitPush".to_string() } else { message.trim().to_string() };
        let c = git(cwd, &["commit", "-q", "--allow-empty", "-m", &msg]);
        if !c.ok {
            return fail(format!("Échec (git commit) : {}", c.last()), false);
        }
    }
    let target = format!("HEAD:refs/heads/{branch}");
    let mut args = vec!["push", "-u"];
    if force {
        args.push("--force");
    }
    args.extend_from_slice(&["origin", &target]);
    let r = run("git", cwd, Duration::from_secs(300), &args);
    if !r.ok {
        return fail(format!("Échec (git push) : {}", r.last()), true);
    }
    let n = sel.len();
    PushResult {
        ok: true,
        message: format!("Poussé sur {branch} ({n} élément{}).", if n > 1 { "s" } else { "" }),
        can_force: false,
        commit: head(),
    }
}

/// Compte GitHub de l'app : celui de GitHub CLI (`gh`), indépendant de Claude.
#[derive(Clone, PartialEq)]
pub enum GitHub {
    Checking,
    /// Compte actif, et tous les comptes connus de `gh` sur github.com.
    Connected { login: String, accounts: Vec<String> },
    SignedOut,
    NoCli,
}

pub fn github_account() -> GitHub {
    let status = run("gh", "", Duration::from_secs(20), &["auth", "status", "--hostname", "github.com"]);
    if status.err.contains("introuvable") {
        return GitHub::NoCli;
    }
    // « Logged in to github.com account NOM (keyring) » puis « Active account: true|false ».
    let text = format!("{}\n{}", status.out, status.err);
    let account_rx = Regex::new(r"account (\S+)").unwrap();
    let (mut accounts, mut active) = (Vec::new(), None);
    for line in text.lines() {
        if line.contains("Logged in to") {
            if let Some(c) = account_rx.captures(line) {
                accounts.push(c[1].to_string());
            }
        } else if line.contains("Active account: true") {
            active = accounts.last().cloned();
        }
    }
    match active.or_else(|| accounts.first().cloned()) {
        Some(login) => GitHub::Connected { login, accounts },
        None => GitHub::SignedOut,
    }
}

/// Étapes de la connexion d'un compte GitHub.
pub enum Login {
    /// Code à saisir sur la page GitHub (déjà copié dans le presse-papiers).
    Code(String),
    Done(Result<(), String>),
}

/// Connecte un compte (nouveau ou existant) : `gh` affiche un code, on ouvre la page GitHub,
/// `gh` attend la validation. Puis git est réglé pour pousser avec ce compte.
pub fn github_login(report: impl Fn(Login)) {
    let child = Command::new("gh")
        .args(["auth", "login", "--hostname", "github.com", "--git-protocol", "https", "--web", "--skip-ssh-key"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return report(Login::Done(Err(format!("gh introuvable ({e})")))),
    };
    let code_rx = Regex::new(r"\b([A-Z0-9]{4}-[A-Z0-9]{4})\b").unwrap();
    let url_rx = Regex::new(r"https://\S+").unwrap();
    let mut last = String::new();
    let (mut code, mut url) = (None::<String>, None::<String>);
    if let Some(err) = child.stderr.take() {
        for line in std::io::BufRead::lines(std::io::BufReader::new(err)).map_while(Result::ok) {
            if code.is_none() {
                code = code_rx.captures(&line).map(|c| c[1].to_string());
            }
            if url.is_none() {
                url = url_rx.find(&line).map(|m| m.as_str().to_string());
                if let (Some(c), Some(u)) = (&code, &url) {
                    report(Login::Code(c.clone()));
                    open_url(u);
                }
            }
            if !line.trim().is_empty() {
                last = line;
            }
        }
    }
    let ok = child.wait().map(|s| s.success()).unwrap_or(false);
    if !ok {
        return report(Login::Done(Err(last.trim().trim_start_matches(['!', 'X', ' ']).to_string())));
    }
    run("gh", "", Duration::from_secs(30), &["auth", "setup-git", "--hostname", "github.com"]);
    report(Login::Done(Ok(())));
}

pub fn github_switch(login: &str) -> Result<(), String> {
    let r = run("gh", "", Duration::from_secs(20), &["auth", "switch", "--hostname", "github.com", "--user", login]);
    if !r.ok {
        return Err(r.last());
    }
    run("gh", "", Duration::from_secs(30), &["auth", "setup-git", "--hostname", "github.com"]);
    Ok(())
}

pub fn github_logout(login: &str) -> Result<(), String> {
    let r = run("gh", "", Duration::from_secs(20), &["auth", "logout", "--hostname", "github.com", "--user", login]);
    if r.ok {
        Ok(())
    } else {
        Err(r.last())
    }
}

/// N'ouvre que des pages de github.com : l'adresse vient de la sortie de `gh`.
fn open_url(url: &str) {
    if !url.starts_with("https://github.com/") {
        return;
    }
    let _ = Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
}

/// Lit une variable d'environnement dans le registre (`machine` : pour tout le PC), développée.
fn registry_env(machine: bool, name: &str) -> String {
    use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (root, key) = if machine {
        (HKEY_LOCAL_MACHINE, wide(r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment"))
    } else {
        (HKEY_CURRENT_USER, wide("Environment"))
    };
    let name = wide(name);
    let mut buf = vec![0u16; 32768];
    let mut size = (buf.len() * 2) as u32;
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let status = unsafe {
        RegGetValueW(root, key.as_ptr(), name.as_ptr(), flags, std::ptr::null_mut(), buf.as_mut_ptr() as *mut _, &mut size)
    };
    if status != 0 {
        return String::new();
    }
    let mut out = vec![0u16; 32768];
    let n = unsafe { ExpandEnvironmentStringsW(buf.as_ptr(), out.as_mut_ptr(), out.len() as u32) } as usize;
    String::from_utf16_lossy(&out[..n.saturating_sub(1).min(out.len())])
}

/// Un programme garde le PATH d'Explorer à son lancement : Git ou GitHub CLI installés
/// depuis restent introuvables. On relit donc le PATH à jour dans le registre et on ajoute
/// les dossiers d'installation habituels, pour ce processus et ceux qu'il lance (git, gh).
pub fn refresh_path() {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let mut dirs: Vec<String> = Vec::new();
    let mut add = |d: &str| {
        let d = d.trim().trim_end_matches('\\').to_string();
        if !d.is_empty() && !dirs.iter().any(|x| x.eq_ignore_ascii_case(&d)) {
            dirs.push(d);
        }
    };
    for d in env("PATH").split(';') {
        add(d);
    }
    for d in registry_env(true, "Path").split(';').chain(registry_env(false, "Path").split(';')) {
        add(d);
    }
    let (pf, local) = (env("ProgramFiles"), env("LOCALAPPDATA"));
    for d in [
        format!(r"{pf}\GitHub CLI"),
        format!(r"{pf}\Git\cmd"),
        format!(r"{local}\Programs\GitHub CLI"),
        format!(r"{local}\Programs\Git\cmd"),
        format!(r"{local}\Microsoft\WinGet\Links"),
    ] {
        if Path::new(&d).is_dir() {
            add(&d);
        }
    }
    std::env::set_var("PATH", dirs.join(";"));
}

/// Vrai si l'outil (`git`, `gh`) se lance.
pub fn tool_available(exe: &str) -> bool {
    run(exe, "", Duration::from_secs(10), &["--version"]).ok
}

/// Installe un logiciel avec winget, dans une console visible (licence et progression).
/// `id` est une constante du code (Git.Git, GitHub.cli).
pub fn winget_install(id: &str) {
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    let _ = Command::new("cmd")
        .raw_arg(format!("/c winget install --id {id} -e --source winget & pause"))
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn();
}

/// Dépôts du compte, puis ceux des organisations dont il fait partie.
pub fn my_repos() -> Option<Vec<String>> {
    let list = |owner: &str| {
        let mut args = vec!["repo", "list"];
        if !owner.is_empty() {
            args.push(owner);
        }
        args.extend_from_slice(&["--limit", "100", "--json", "url", "-q", ".[].url"]);
        let r = run("gh", "", Duration::from_secs(60), &args);
        r.ok.then(|| lines(&r.out))
    };
    let mut repos = list("")?;
    let orgs = run("gh", "", Duration::from_secs(30), &["api", "user/orgs", "-q", ".[].login"]);
    for org in lines(&orgs.out) {
        repos.extend(list(&org).unwrap_or_default());
    }
    Some(repos)
}

/// « propriétaire/dépôt » d'une adresse GitHub (https ou ssh).
fn github_slug(remote: &str) -> Option<String> {
    let rest = remote.trim().split("github.com").nth(1)?.trim_start_matches([':', '/']);
    let slug = rest.trim_end_matches('/').trim_end_matches(".git");
    (slug.split('/').count() == 2).then(|| slug.to_string())
}

/// Fichiers déjà sur la branche du dépôt GitHub (lus par l'API, sans rien télécharger),
/// réduits à ceux présents dans le projet : de quoi pré-cocher un projet poussé par un
/// autre moyen (Claude, site GitHub…). Renvoie aussi combien sont présents ici, et en ligne.
pub fn remote_selection(cwd: &str, remote: &str, branch: &str) -> Option<(Vec<String>, usize, usize)> {
    let slug = github_slug(remote)?;
    let branch = if branch.trim().is_empty() { "main" } else { branch.trim() };
    let r = run(
        "gh",
        "",
        Duration::from_secs(60),
        &["api", &format!("repos/{slug}/git/trees/{branch}?recursive=1"), "-q", r#".tree[] | select(.type=="blob") | .path"#],
    );
    if !r.ok {
        return None;
    }
    let files = lines(&r.out);
    let total = files.len();
    let present: Vec<String> = files.into_iter().filter(|f| full(cwd, f).exists()).collect();
    let here = present.len();
    Some((normalize(cwd, present, &ignored(cwd)), here, total))
}

pub fn remote_branches(remote: &str) -> Vec<String> {
    let r = run("git", "", Duration::from_secs(60), &["ls-remote", "--heads", remote]);
    lines(&r.out).iter().filter_map(|l| l.split("refs/heads/").nth(1).map(String::from)).collect()
}

pub fn create_repo(name: &str, public: bool) -> Result<String, String> {
    let r = run("gh", "", Duration::from_secs(60), &["repo", "create", name, if public { "--public" } else { "--private" }]);
    if r.ok {
        Ok(format!("{}.git", lines(&r.out).last().cloned().unwrap_or_default()))
    } else {
        Err(r.last())
    }
}

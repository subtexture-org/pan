//! pan — the command line. A thin client of pand; it never touches a store's
//! media or graph itself. Every answer it prints came from the graph. Only
//! `pan store add` and `remove` write files: a store's folder and pan.yml,
//! and pand's config.
//!
//!   pan put   [<org/store>] <file> [key=value …] → <pan/Image/id> or <pan/Video/id>; the fields set on it at once
//!   pan info  <pan/Image/id>         → the facts the graph holds about it
//!   pan state <pan/Image/id>         → what has been done to it (per stage)
//!   pan get   [--thumbnail] <pan/Image/id> <file> → the file itself (or its thumbnail), written to <file>
//!   pan query ['<id>' [name=value …]]  → run a STORED query by its id ('<soul/Query/x>'); alone, list them
//!   pan sparql [<org/store>] "<sparql>" → W3C results JSON
//!   pan store list | add | remove    → the stores this machine's pand serves; set one up
//!   pan set   <pan/Image/id> key=value … → write any fact pan.ttl declares on an image (rating=4 isPicked=true)
//!   pan unset <pan/Image/id> key …       → remove them
//!   pan redo  <pan/Image/id> embed
//!   pan imageset create [<org/store>] [<id>] "<description>" → <pan/ImageSet/id>; <id> is the name
//!   pan imageset list   [<org/store>]                 → every set in the store
//!   pan imageset show   <pan/ImageSet/id>           → its facts and its media
//!   pan imageset add    <pan/ImageSet/id> <pan/Image/id>
//!   pan imageset remove <pan/ImageSet/id> <pan/Image/id>
//!
//! `<org/store>` names a store the way `pan store list` lists it: a soul's is
//! squad/username (`mysquad/alice`), a machine with no squad has
//! `default/default`; absent = pand's configured default. No flags.

use anyhow::{anyhow, bail, Context, Result};
use std::path::Path;

fn usage() -> ! {
    eprintln!(
        "pan {} — talks to pand\n\n\
         USAGE:\n  \
           pan put   [<org/store>] <file> [key=value …]\n      \
               Put an image or a video in the Pan. The file is sent as it is;\n      \
               <org/store> names the store the way `pan store list` lists it, for a\n      \
               soul squad/username (mysquad/alice);\n      \
               without it the file lands in pand's default store. Each key=value\n      \
               sets one field on the new media once it is in, the same as\n      \
               `pan set`: the keys are the properties pan.ttl declares on an\n      \
               image or on any media (rating, description, renderPrompt,\n      \
               mediaCreatedDate, isPicked, …), plus relatedToId='<pan/ImageSet/id>'\n      \
               to put it in a set or relatedToId='<pan/Image/id>' to link it to\n      \
               the image it was made from. A key it does not declare is\n      \
               refused, and the refusal lists every key it does.\n  \
           pan info  <pan/Image/id>\n      \
               Every fact pand holds about one image or video (<pan/Video/id>\n      \
               works wherever <pan/Image/id> does).\n  \
           pan state <pan/Image/id>\n      \
               Which stages have run for it and which are still queued.\n  \
           pan get   [--thumbnail] <pan/Image/id> <file>\n      \
               Write the file itself, or its thumbnail, to <file>.\n  \
           pan query ['<id>' [name=value …]]\n      \
               Run a STORED query: a Query document saved in your soul or\n      \
               delivered by a kit, fetched from gitlexd, named by its id in\n      \
               quotes: pan query '<soul/Query/recent>'. Alone, lists them.\n      \
               Pan runs only queries whose service is pan; any other is\n      \
               refused and named for `syrinx query '<id>'`.\n  \
           pan sparql [<org/store>] \"<sparql>\"\n      \
               Run SPARQL you type against one store's graph; the default\n      \
               store when no store is named. pan: is declared for you, and a\n      \
               short address like <pan/Image/id> is read as that store's own,\n      \
               the same as in `pan info`.\n  \
           pan store list\n      \
               List the stores pand serves, with the default marked.\n  \
           pan store add [<path>] [--org <squad>] [--name <store>] [--owner <soul>]…\n      \
                         [--visibility private|shared|public] [--reader <address>]…\n      \
                         [--default] [--dry-run] [--restart]\n      \
               Set a store up and list it for pand. A soul repo's store is\n      \
               <repo>/.pan, named by its .lex/repo.yml; any other folder gets a\n      \
               new store at <path>/.pan with a pan.yml naming its org and name\n      \
               and who may use it. At a terminal it asks for what is missing;\n      \
               from a script it never asks, and needs --org and --name for a\n      \
               new store. pand serves it after a restart (--restart does it).\n  \
           pan store remove <org/store> [--restart]\n      \
               Take a store off pand's list. Its folder is left as it is.\n  \
           pan daemon run | start | stop | restart | status [--json]\n      \
               Start, stop or ask after pand itself. `start` runs it in the\n      \
               background and returns once it answers. See `pand help`.\n  \
           pan set   <pan/Image/id> rating=4 isPicked=true isRejected=false\n      \
               Set fields on media already in the Pan; same keys as `pan put`.\n      \
               Numbers and true/false are typed, everything else is text. A\n      \
               value replaces the old one; relatedToId='<pan/ImageSet/id>' ADDS\n      \
               a link (to a set, an image or a video in the same store) and\n      \
               leaves the links already there.\n  \
           pan unset <pan/Image/id> rating relatedToId='<pan/ImageSet/id>'\n      \
               Remove a field you set. A link comes off one at a time, named.\n  \
           pan delete-plan <pan/Image/id> [<pan/Video/id> …]\n      \
               What deleting each one would move to the trash: its files, how\n      \
               much disk, the sets it is in. Changes nothing.\n  \
           pan delete <pan/Image/id> [<pan/Video/id> …]\n      \
               Delete images or videos. Each one leaves the Pan at once and is\n      \
               kept in its store's trash for 30 days, where `pan trash restore`\n      \
               can bring it back. After that it is removed from disk for good.\n  \
           pan trash list [<org/store>]\n      \
               What is in the trash, and when each item will be removed for\n      \
               good; every store when none is named.\n  \
           pan trash restore <pan/Image/id> [<pan/Video/id> …]\n      \
               Bring deleted media back: its file, its captions and other\n      \
               records, its place in search. A set it was in that has since\n      \
               been deleted is named, not remade.\n  \
           pan trash empty <org/store>\n      \
               Remove everything in one store's trash from disk now. No undo.\n  \
           pan import <org/store> <folder|file.parquet> [--set <id>] [--limit N] [--shuffle]\n      \
                      [--image COL] [--title COL] [--description COL]\n      \
               Put many pictures in the Pan: every image in a folder (walked\n      \
               in name order), or every row of Parquet files (a .parquet file,\n      \
               or a folder holding any) such as Hugging Face datasets ship. The\n      \
               image column (default image) holds bytes or a struct with a\n      \
               bytes field; the title and description columns, when the file\n      \
               has them, become pan:title and pan:description. A picture the\n      \
               store already holds is passed over, so a run can be repeated or\n      \
               picked up again. --set puts every picture in that set, made if\n      \
               missing. --limit stops after N new pictures. --shuffle takes them\n      \
               in random order (Parquet: files, row groups and rows in each).\n  \
           pan export <org/store> <pan/ImageSet/id> <to-org/store> [--limit N] [--dry-run]\n      \
               Copy a set's images into another store whole: the picture, its\n      \
               thumbnail, captions and every other record, and every vector, so\n      \
               nothing is computed again there. The other store gets the set.\n      \
               Sent in batches of N (default 100) until none remain; safe to run\n      \
               again. --dry-run counts and copies nothing.\n  \
           pan redo  <pan/Image/id> embed\n      \
               Run one stage again. The stages: embed, embed-8b, dino, siglip2,\n      \
               iqa, caption, pose, segment, depth, face, color-light, pose-geo, face-primary,\n      \
               face-affect.\n      \
               Images only; videos do not go through the stages.\n  \
           pan imageset create [<org/store>] [<id>] \"<description>\"\n      \
               Start a set of images. <id> is the set's name and its address,\n      \
               <pan/ImageSet/<id>>: letters, digits, - and _, not already a\n      \
               media id or a set. Without one the set gets a random id. The\n      \
               store's name, when given, comes first.\n  \
           pan imageset set    <pan/ImageSet/id> title=\"<text>\" createdDate=<date> description=\"<text>\"\n      \
               Change a set's title, date or description, any of them. A title\n      \
               is one line of any text; title= with nothing after it removes it.\n      \
               The date is RFC3339 with a zone (2026-11-04T18:30:00-08:00); the\n      \
               images in the set are not touched.\n  \
           pan imageset list   [<org/store>]\n      \
               The sets in one store; the default store when none is named.\n  \
           pan imageset show   <pan/ImageSet/id>\n      \
               The images in a set.\n  \
           pan imageset add    <pan/ImageSet/id> <pan/Image/id>\n  \
           pan imageset remove <pan/ImageSet/id> <pan/Image/id>\n      \
               Put an image in a set, or take it out.\n  \
           pan imageset delete <pan/ImageSet/id>\n      \
               Destroy a set: every image loses its link to it and the set is\n      \
               gone for good. Says what it will do and asks for the set id back\n      \
               before doing it.\n  \
           pan videoset create|set|list|show|add|remove|delete …\n      \
               The same seven commands for sets of videos (<pan/VideoSet/id>): the\n      \
               clips of one film, say. A VideoSet takes videos only, an ImageSet\n      \
               images only.\n\n\
         FROM AN ID TO THE FILE\n  \
           pan info '<pan/Image/k7m2p9x4>'    every fact about it, from any store\n  \
           pan get '<pan/Image/k7m2p9x4>' out.png\n      \
               The file itself; pan get --thumbnail <id> <file> for a small\n      \
               one. It sends your soul's token, as every pan command does;\n      \
               plain curl needs -H \"Authorization: Bearer $(git lex identity token)\"\n      \
               on a machine that enforces it. pand finds the store.\n      \
               pan:mediaPath is relative to a folder only pand knows: fetch\n      \
               through pand, do not look on disk.\n\n\
         pand must be running (start it with: pand). Config: {}",
        env!("CARGO_PKG_VERSION"),
        pan::daemon::config::config_file().display()
    );
    std::process::exit(2);
}

/// `org/store`, the way a store is named on this command line, from one row
/// of `GET /pan/stores`.
fn store_id_of(row: &serde_json::Value) -> Option<String> {
    let part = |k: &str| row.get(k).and_then(|x| x.as_str());
    Some(format!("{}/{}", part("org")?, part("store")?))
}

/// The soul this command runs in: the squad and username in the nearest
/// `.lex/repo.yml` above the current folder.
fn soul_names() -> Result<(String, String)> {
    let mut dir = std::env::current_dir()?;
    loop {
        let yml = dir.join(".lex/repo.yml");
        if yml.is_file() {
            let v: serde_yaml::Value = serde_yaml::from_str(&std::fs::read_to_string(&yml)?)?;
            let get = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
            return match (get("squad"), get("username")) {
                (Some(q), Some(u)) => Ok((q, u)),
                _ => bail!("{} has no squad and username, so it holds no stored queries Pan can reach.", yml.display()),
            };
        }
        if !dir.pop() {
            bail!("This folder is not inside a soul. Stored queries live in a soul: run `pan query` from inside one.");
        }
    }
}

/// Where gitlexd answers: `GITLEXD_URL` if set, else `gitlex` (or
/// `git-lex`) in the machine's shared `[ports]` table, else its default port.
fn gitlexd_url() -> Result<String> {
    if let Ok(url) = std::env::var("GITLEXD_URL") {
        if !url.trim().is_empty() {
            return Ok(url);
        }
    }
    let mut port = None;
    if let Ok(paths) = tessera::SubtexturePaths::from_env() {
        let file = paths.global_config_file();
        for key in ["gitlex", "git-lex"] {
            if let Some(p) = pan::daemon::config::shared_port(&file, key)? {
                port = Some(p);
                break;
            }
        }
    }
    Ok(format!("http://127.0.0.1:{}", port.unwrap_or(GITLEXD_DEFAULT_PORT)))
}

/// gitlexd's compiled default port.
const GITLEXD_DEFAULT_PORT: u16 = 7401;

/// `pan query ['<id>' [name=value …]]`: fetch a stored query from gitlexd,
/// with its parameters put in, and run it here if it is a Pan query.
fn stored_query(c: &reqwest::blocking::Client, base: &str, rest: &[String]) -> Result<()> {
    let (squad, username) = soul_names()?;
    let gitlexd = gitlexd_url()?;
    let soul = format!("{gitlexd}/git-lex/{squad}/{username}/query");
    let token = own_token();
    let send = |r: reqwest::blocking::RequestBuilder| match &token {
        Some(t) => r.bearer_auth(t),
        None => r,
    };
    let not_up = |e: reqwest::Error| if e.is_connect() { anyhow!("gitlexd is not running (start it with: gitlexd start)") } else { anyhow!("{e}") };
    let Some((id, params)) = rest.split_first() else {
        let v = check(send(c.get(&soul)).send().map_err(not_up)?)?;
        for q in v.get("queries").and_then(|q| q.as_array()).into_iter().flatten() {
            let text = |k: &str| q.get(k).and_then(|x| x.as_str()).unwrap_or("");
            println!("{:<36} {:<9} {}", text("id"), q.get("service").and_then(|x| x.as_str()).unwrap_or("(none)"), text("title"));
        }
        return Ok(());
    };
    if id.contains(char::is_whitespace) || id.contains('{') {
        bail!("That is SPARQL text. `pan query` runs a stored query by its id; run text with `pan sparql \"...\"`.");
    }
    let mut given = serde_json::Map::new();
    for p in params {
        let Some((k, v)) = p.split_once('=') else { bail!("'{p}' carries no value. A parameter is written name=value.") };
        given.insert(k.to_string(), serde_json::Value::String(v.to_string()));
    }
    let found = check(send(c.post(&soul).json(&serde_json::json!({ "id": id, "params": given }))).send().map_err(not_up)?)?;
    let service = found.get("service").and_then(|x| x.as_str()).unwrap_or("");
    if service != "pan" {
        bail!("This query runs against {service}. Pan runs only pan queries.\nRun it with: syrinx query '{id}'");
    }
    let sparql = found.get("sparql").and_then(|x| x.as_str()).unwrap_or("");
    let resp = c
        .post(format!("{base}/query"))
        .json(&serde_json::json!({ "store": format!("{squad}/{username}"), "query": sparql }))
        .send()
        .map_err(not_running)?;
    let status = resp.status();
    let text = resp.text()?;
    if !status.is_success() {
        return Err(anyhow!("{status}: {text}"));
    }
    println!("{text}");
    Ok(())
}

fn base() -> Result<String> {
    Ok(format!("{}/pan", pan::daemon::config::DaemonConfig::load()?.base_url()))
}

/// The token that says which soul is calling: the one git-lex mints for the
/// soul this command runs in. None outside a soul, or with no git-lex.
fn own_token() -> Option<String> {
    std::process::Command::new("git")
        .args(["lex", "identity", "token"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|t| !t.is_empty())
}

/// The client every request to pand goes through. It carries the caller's
/// token when there is one, so pand knows whose request it is; a machine in
/// enforced mode answers nothing without it.
fn client() -> reqwest::blocking::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(value) = own_token().and_then(|t| reqwest::header::HeaderValue::from_str(&format!("Bearer {t}")).ok()) {
        headers.insert(reqwest::header::AUTHORIZATION, value);
    }
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .default_headers(headers)
        .build()
        .expect("http client")
}

fn not_running(e: reqwest::Error) -> anyhow::Error {
    if e.is_connect() {
        anyhow!("pand is not running (start it with: pand)")
    } else {
        anyhow!("{e}")
    }
}

fn media_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("png") => "image/png",
        // Video. pand sniffs the ftyp box itself, so a wrong guess here is
        // caught there with a clear message.
        Some("mp4") | Some("m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        _ => "application/octet-stream",
    }
}

fn check(resp: reqwest::blocking::Response) -> Result<serde_json::Value> {
    let status = resp.status();
    let text = resp.text()?;
    if !status.is_success() {
        let msg = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(String::from))
            .unwrap_or(text);
        return Err(anyhow!("{status}: {msg}"));
    }
    serde_json::from_str(&text).context("pand answered with something that is not JSON")
}

/// `true`/`false` become booleans, whole numbers become numbers, anything
/// else stays text; pand checks the value against the ontology either way.
/// A key given twice carries both values, as a list: `relatedToId=<set>
/// relatedToId=<still>` is the everyday case. A value field given twice is
/// still one key; pand then refuses the list, naming the field.
fn push_field(map: &mut serde_json::Map<String, serde_json::Value>, k: &str, v: serde_json::Value) {
    match map.get_mut(k) {
        Some(serde_json::Value::Array(items)) => items.push(v),
        Some(existing) => {
            let first = existing.take();
            *existing = serde_json::Value::Array(vec![first, v]);
        }
        None => {
            map.insert(k.to_string(), v);
        }
    }
}

fn json_value(v: &str) -> serde_json::Value {
    match v {
        "true" => serde_json::Value::Bool(true),
        "false" => serde_json::Value::Bool(false),
        _ => match v.parse::<i64>() {
            Ok(n) => serde_json::Value::from(n),
            Err(_) => serde_json::Value::String(v.to_string()),
        },
    }
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_048_576.0)
}

/// One line for a deleted, or about to be deleted, media object.
fn print_trashed(v: &serde_json::Value, what: &str) {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
    let n = |k: &str| v.get(k).and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0);
    let sets: Vec<&str> = v
        .get("sets")
        .and_then(|x| x.as_array())
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str())
        .collect();
    println!(
        "{what}  {}  store {}  {} files  {}{}{}",
        s("id"),
        s("store"),
        n("files"),
        megabytes(v.get("bytes").and_then(|b| b.as_u64()).unwrap_or(0)),
        if sets.is_empty() { String::new() } else { format!("  in {}", sets.join(" ")) },
        if what == "in trash" {
            format!("  deleted {}  removed for good after {}", s("trashed_date"), s("removed_after"))
        } else {
            String::new()
        },
    );
}

fn encode_id(id: &str) -> String {
    // The bracket form travels as one URL path segment: every byte outside
    // the unreserved set is percent-encoded, so a mistyped id holding `?`,
    // `#` or a space reaches pand whole and is refused by name there
    // (pand takes ids of [A-Za-z0-9_-] only), not cut at a query or fragment.
    id.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_id_is_one_path_segment_whatever_it_holds() {
        assert_eq!(super::encode_id("<pan/Image/k7m2>"), "%3Cpan%2FImage%2Fk7m2%3E");
        assert_eq!(super::encode_id("a?b#c d%"), "a%3Fb%23c%20d%25");
    }
}

fn main() -> Result<()> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let (cmd, rest) = match argv.split_first() {
        Some((c, r)) => (c.as_str(), r.to_vec()),
        None => usage(),
    };
    // `pan daemon <verb>` is `pand daemon <verb>`: the pand installed beside
    // this pan, or the one on the PATH.
    if cmd == "daemon" {
        use std::os::unix::process::CommandExt;
        let beside = std::env::current_exe().ok().map(|p| p.with_file_name("pand")).filter(|p| p.exists());
        let pand = beside.unwrap_or_else(|| std::path::PathBuf::from("pand"));
        let failed = std::process::Command::new(&pand).arg("daemon").args(&rest).exec();
        bail!("could not run {}: {failed}", pand.display());
    }
    let base = base()?;
    let c = client();

    match cmd {
        // "put": put it in the Pan. Not "store", which is what the folder
        // and its graph are called.
        "put" => {
            // Positional words are the store and the file; anything with an
            // `=` is a field to set once the file is in, the same key=value
            // as `pan set`, so a generator that bypasses the render queue
            // can hand over a bare file and its prompt in one call.
            let (words, pairs): (Vec<&String>, Vec<&String>) =
                rest.iter().partition(|a| !a.contains('='));
            let (user, file) = match words.as_slice() {
                [file] => (None, Path::new(file.as_str())),
                [user, file] => (Some((*user).clone()), Path::new(file.as_str())),
                _ => usage(),
            };
            let mut fields = serde_json::Map::new();
            for pair in &pairs {
                let (k, v) = pair.split_once('=').expect("partitioned on '='");
                if k.is_empty() {
                    return Err(anyhow!("expected key=value, got {pair} (example: renderPrompt=\"a cat\")"));
                }
                push_field(&mut fields, k, json_value(v));
            }
            let bytes = std::fs::read(file).with_context(|| format!("read {}", file.display()))?;
            // The file IS the request: raw bytes, media type in the header.
            // Whatever XMP it carries is its metadata; nothing else is sent.
            let url = match &user {
                Some(u) => format!("{base}/{u}/media"),
                None => format!("{base}/media"),
            };
            let v = check(
                c.post(url)
                    .header(reqwest::header::CONTENT_TYPE, media_type_for(file))
                    .body(bytes)
                    .send()
                    .map_err(not_running)?,
            )?;
            let id = v.get("id").and_then(|i| i.as_str()).unwrap_or("?").to_string();
            if !fields.is_empty() {
                // The file is in; now the fields. A refused field is reported
                // with the id, so the stored file is not lost from view.
                check(
                    c.post(format!("{base}/media/{}/set", encode_id(&id)))
                        .json(&fields)
                        .send()
                        .map_err(not_running)?,
                )
                .with_context(|| format!("{id} is stored; setting its fields failed"))?;
            }
            println!("{id}");
            Ok(())
        }
        "info" | "state" => {
            let [id] = rest.as_slice() else { usage() };
            let tail = if cmd == "info" { "facts" } else { "state" };
            let v = check(
                c.get(format!("{base}/media/{}/{tail}", encode_id(id)))
                    .send()
                    .map_err(not_running)?,
            )?;
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }
        "get" => {
            let (thumb, args) = match rest.split_first() {
                Some((f, more)) if f == "--thumbnail" => (true, more),
                _ => (false, rest.as_slice()),
            };
            let [id, out] = args else { usage() };
            let tail = if thumb { "/thumbnail" } else { "" };
            let resp = c
                .get(format!("{base}/media/{}{tail}", encode_id(id)))
                .send()
                .map_err(not_running)?;
            let status = resp.status();
            if !status.is_success() {
                return Err(anyhow!("{status}: {}", resp.text().unwrap_or_default()));
            }
            let bytes = resp.bytes()?;
            std::fs::write(out, &bytes).with_context(|| format!("write {out}"))?;
            println!("{out}  {} bytes", bytes.len());
            Ok(())
        }
        "query" => stored_query(&c, &base, &rest),
        "sparql" => {
            let (user, sparql) = match rest.as_slice() {
                [q] => (None, q.clone()),
                [user, q] => (Some(user.clone()), q.clone()),
                _ => usage(),
            };
            let resp = c
                .post(format!("{base}/query"))
                .json(&serde_json::json!({ "store": user, "query": sparql }))
                .send()
                .map_err(not_running)?;
            let status = resp.status();
            let text = resp.text()?;
            if !status.is_success() {
                return Err(anyhow!("{status}: {text}"));
            }
            println!("{text}");
            Ok(())
        }
        "set" => {
            let Some((id, pairs)) = rest.split_first() else {
                usage()
            };
            if pairs.is_empty() {
                usage();
            }
            let mut body = serde_json::Map::new();
            for pair in pairs {
                let Some((k, v)) = pair.split_once('=') else {
                    return Err(anyhow!(
                        "expected key=value, got {pair} (example: rating=4)"
                    ));
                };
                push_field(&mut body, k, json_value(v));
            }
            let v = check(
                c.post(format!("{base}/media/{}/set", encode_id(id)))
                    .json(&body)
                    .send()
                    .map_err(not_running)?,
            )?;
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }
        "unset" => {
            let Some((id, keys)) = rest.split_first() else {
                usage()
            };
            if keys.is_empty() {
                usage();
            }
            let v = check(
                c.post(format!("{base}/media/{}/unset", encode_id(id)))
                    .json(&keys)
                    .send()
                    .map_err(not_running)?,
            )?;
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }
        "delete-plan" | "delete" => {
            if rest.is_empty() {
                usage();
            }
            let doing = cmd == "delete";
            let (mut files, mut bytes) = (0usize, 0u64);
            for id in &rest {
                let url = if doing {
                    format!("{base}/media/{}", encode_id(id))
                } else {
                    format!("{base}/media/{}/delete-plan", encode_id(id))
                };
                let req = if doing { c.delete(url) } else { c.get(url) };
                // The first one that fails stops the run: what came before
                // it is in the trash, what comes after is untouched.
                let v = check(req.send().map_err(not_running)?)
                    .with_context(|| format!("{id}: stopped here; the ones after it were not touched"))?;
                print_trashed(&v, if doing { "deleted" } else { "would delete" });
                files += v.get("files").and_then(|f| f.as_array()).map(|f| f.len()).unwrap_or(0);
                bytes += v.get("bytes").and_then(|b| b.as_u64()).unwrap_or(0);
            }
            if doing {
                eprintln!(
                    "{} deleted: {files} files, {} moved to the trash. `pan trash restore <id>` brings one back; after 30 days they are removed for good.",
                    rest.len(),
                    megabytes(bytes)
                );
            } else {
                eprintln!(
                    "{} would be deleted: {files} files, {}. Nothing was changed.",
                    rest.len(),
                    megabytes(bytes)
                );
            }
            Ok(())
        }
        "trash" => {
            let Some((sub, args)) = rest.split_first() else {
                usage()
            };
            match (sub.as_str(), args) {
                ("list", stores) if stores.len() <= 1 => {
                    let ids: Vec<String> = match stores.first() {
                        Some(s) => vec![s.clone()],
                        None => check(c.get(format!("{base}/stores")).send().map_err(not_running)?)?
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(store_id_of)
                            .collect(),
                    };
                    let (mut n, mut bytes) = (0usize, 0u64);
                    for store in ids {
                        let v = check(
                            c.get(format!("{base}/{store}/trash"))
                                .send()
                                .map_err(not_running)?,
                        )?;
                        for t in v.as_array().into_iter().flatten() {
                            print_trashed(t, "in trash");
                            n += 1;
                            bytes += t.get("bytes").and_then(|b| b.as_u64()).unwrap_or(0);
                        }
                    }
                    eprintln!("{n} in the trash, {}.", megabytes(bytes));
                    Ok(())
                }
                ("restore", ids) if !ids.is_empty() => {
                    for id in ids {
                        let v = check(
                            c.post(format!("{base}/trash/{}/restore", encode_id(id)))
                                .send()
                                .map_err(not_running)?,
                        )
                        .with_context(|| format!("{id}: stopped here; the ones after it were not touched"))?;
                        println!("{}", serde_json::to_string_pretty(&v)?);
                    }
                    Ok(())
                }
                ("empty", [store]) => {
                    // Irreversible, so it says what it is about to do and
                    // asks for the store's name back, as deleting a set does.
                    let v = check(
                        c.get(format!("{base}/{store}/trash"))
                            .send()
                            .map_err(not_running)?,
                    )?;
                    let items = v.as_array().cloned().unwrap_or_default();
                    if items.is_empty() {
                        eprintln!("The trash of {store} is empty. Nothing to do.");
                        return Ok(());
                    }
                    let bytes: u64 = items.iter().filter_map(|t| t.get("bytes").and_then(|b| b.as_u64())).sum();
                    eprintln!(
                        "This removes {} deleted media from disk for good ({}), every file of each one.\n\
                         There is no undo.\n\
                         Type the store's name ({store}) to confirm, or anything else to stop:",
                        items.len(),
                        megabytes(bytes)
                    );
                    let mut answer = String::new();
                    std::io::stdin().read_line(&mut answer).context("read the confirmation")?;
                    if answer.trim() != store.as_str() {
                        bail!("not confirmed. Nothing was removed.");
                    }
                    let gone = check(
                        c.delete(format!("{base}/{store}/trash"))
                            .send()
                            .map_err(not_running)?,
                    )?;
                    eprintln!(
                        "{} removed for good.",
                        gone.as_array().map(|g| g.len()).unwrap_or(0)
                    );
                    Ok(())
                }
                _ => usage(),
            }
        }
        "redo" => {
            let [id, stage] = rest.as_slice() else {
                usage()
            };
            let v = check(
                c.post(format!("{base}/media/{}/redo", encode_id(id)))
                    .json(&serde_json::json!({ "stage": stage }))
                    .send()
                    .map_err(not_running)?,
            )?;
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }
        noun @ ("imageset" | "videoset") => {
            // One block for both kinds: the noun picks the routes.
            let plural = format!("{noun}s");
            let Some((sub, args)) = rest.split_first() else {
                usage()
            };
            match (sub.as_str(), args) {
                ("create", args) => {
                    // `create <id> "<description>"` names the set (the id
                    // IS the readable name, for both kinds);
                    // `create "<description>"` alone takes a random id.
                    // A store goes first: `create <org/store> <id> "<d>"`.
                    let (user, id, description) = match args {
                        [d] => (None, None, d.clone()),
                        [id, d] => (None, Some(id.clone()), d.clone()),
                        [user, id, d] => (Some(user.clone()), Some(id.clone()), d.clone()),
                        _ => usage(),
                    };
                    // The two-word form is `<id> "<description>"`, never
                    // `<org/store> "<description>"`. A store's name in the
                    // id's place would make a set called `mysquad/alice`,
                    // which no set can be; say so instead.
                    if let (None, Some(id)) = (&user, &id) {
                        let stores = check(c.get(format!("{base}/stores")).send().map_err(not_running)?)?;
                        let is_store = stores
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|s| store_id_of(s).as_deref() == Some(id.as_str()));
                        if is_store {
                            bail!(
                                "{id} is a store, not a set id. To make a set in that store, name the set too:\n  \
                                 pan {noun} create {id} <id> \"{description}\"\n\
                                 Nothing was created."
                            );
                        }
                    }
                    let url = match &user {
                        Some(u) => format!("{base}/{u}/{plural}"),
                        None => format!("{base}/{plural}"),
                    };
                    let mut body = serde_json::json!({ "description": description });
                    if let Some(id) = &id {
                        body["id"] = serde_json::Value::String(id.clone());
                    }
                    let v = check(
                        c.post(url)
                            .json(&body)
                            .send()
                            .map_err(not_running)?,
                    )?;
                    println!("{}", v.get("id").and_then(|i| i.as_str()).unwrap_or("?"));
                    Ok(())
                }
                ("list", args) => {
                    let url = match args {
                        [] => format!("{base}/{plural}"),
                        [user] => format!("{base}/{user}/{plural}"),
                        _ => usage(),
                    };
                    let v = check(c.get(url).send().map_err(not_running)?)?;
                    for s in v.as_array().into_iter().flatten() {
                        // A set with a title shows it ahead of the
                        // description; one without prints as before.
                        let description = s.get("description").and_then(|x| x.as_str()).unwrap_or("");
                        let text = match s.get("title").and_then(|x| x.as_str()) {
                            Some(t) if description.is_empty() => t.to_string(),
                            Some(t) => format!("{t} | {description}"),
                            None => description.to_string(),
                        };
                        println!(
                            "{}  {}  {}",
                            s.get("id").and_then(|x| x.as_str()).unwrap_or("?"),
                            s.get("created_date")
                                .and_then(|x| x.as_str())
                                .unwrap_or("?"),
                            text,
                        );
                    }
                    Ok(())
                }
                ("set", [set, pairs @ ..]) if !pairs.is_empty() => {
                    // createdDate=, title= and description=, the facts of a
                    // set a person may change.
                    let mut body = serde_json::Map::new();
                    for pair in pairs {
                        let Some((k, v)) = pair.split_once('=') else {
                            bail!("expected key=value, got {pair} (example: createdDate=2026-11-04T18:30:00-08:00)");
                        };
                        body.insert(k.to_string(), serde_json::Value::String(v.to_string()));
                    }
                    let v = check(
                        c.post(format!("{base}/{plural}/{}/set", encode_id(set)))
                            .json(&body)
                            .send()
                            .map_err(not_running)?,
                    )?;
                    println!("{}", serde_json::to_string_pretty(&v)?);
                    Ok(())
                }
                ("show", [id]) => {
                    let v = check(
                        c.get(format!("{base}/{plural}/{}", encode_id(id)))
                            .send()
                            .map_err(not_running)?,
                    )?;
                    println!("{}", serde_json::to_string_pretty(&v)?);
                    Ok(())
                }
                ("delete", [set]) => {
                    // Irreversible, so it says what it is about to do and
                    // asks for the set id back before doing it. Piping the
                    // id in works the same way.
                    let shown = check(
                        c.get(format!("{base}/{plural}/{}", encode_id(set)))
                            .send()
                            .map_err(not_running)?,
                    )?;
                    let id = shown.get("id").and_then(|x| x.as_str()).unwrap_or(set).to_string();
                    let members = shown.get("media").and_then(|m| m.as_array()).map(|m| m.len()).unwrap_or(0);
                    let description = shown.get("description").and_then(|x| x.as_str()).unwrap_or("");
                    eprintln!(
                        "This destroys the set {id}{}.\n\
                         Its link is removed from {members} media file{}, in the graph and in each image's file,\n\
                         and the set itself is deleted. There is no undo.\n\
                         Type the set id ({}) to confirm, or anything else to stop:",
                        if description.is_empty() { String::new() } else { format!(" ({description})") },
                        if members == 1 { "" } else { "s" },
                        pan::bare_id(&id),
                    );
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line).context("read confirmation")?;
                    if pan::bare_id(line.trim()) != pan::bare_id(&id) || line.trim().is_empty() {
                        eprintln!("Not deleted; {id} is as it was.");
                        std::process::exit(1);
                    }
                    let v = check(
                        c.delete(format!("{base}/{plural}/{}", encode_id(&id)))
                            .send()
                            .map_err(not_running)?,
                    )?;
                    println!("{}", serde_json::to_string_pretty(&v)?);
                    Ok(())
                }
                ("add" | "remove", [set, media]) => {
                    let v = check(
                        c.post(format!("{base}/{plural}/{}/{sub}", encode_id(set)))
                            .json(&serde_json::json!({ "media": media }))
                            .send()
                            .map_err(not_running)?,
                    )?;
                    println!("{}", serde_json::to_string_pretty(&v)?);
                    Ok(())
                }
                _ => usage(),
            }
        }
        "import" => {
            let mut opts = std::collections::HashMap::new();
            let mut shuffle = false;
            let mut words = Vec::new();
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--shuffle" => shuffle = true,
                    "--set" | "--limit" | "--image" | "--title" | "--description" => {
                        opts.insert(a.trim_start_matches('-').to_string(), it.next().cloned().unwrap_or_else(|| usage()));
                    }
                    _ => words.push(a.clone()),
                }
            }
            let [store, path] = words.as_slice() else { usage() };
            let limit: Option<usize> = opts.get("limit").map(|n| n.parse().unwrap_or_else(|_| usage()));
            let mut columns = pan::import::Columns::default();
            for (k, slot) in [("image", &mut columns.image), ("title", &mut columns.title), ("description", &mut columns.description)] {
                if let Some(v) = opts.get(k) {
                    *slot = v.clone();
                }
            }
            let source = pan::import::source_of(std::path::Path::new(path))?;
            let set = opts.get("set").cloned();
            if let Some(id) = &set {
                let got = c.get(format!("{base}/{store}/imagesets/{}", encode_id(id))).send().map_err(not_running)?;
                if got.status() == reqwest::StatusCode::NOT_FOUND {
                    check(c.post(format!("{base}/{store}/imagesets")).json(&serde_json::json!({ "id": id })).send().map_err(not_running)?)?;
                    eprintln!("made the set <pan/ImageSet/{id}> in {store}");
                } else {
                    check(got)?;
                }
            }
            let (mut stored, mut already) = (0usize, 0usize);
            let skipped = std::cell::Cell::new(0usize);
            let mut members: Vec<String> = Vec::new();
            let add_members = |members: &mut Vec<String>| -> Result<()> {
                if let (Some(id), false) = (&set, members.is_empty()) {
                    check(
                        c.post(format!("{base}/{store}/imagesets/{}/add", encode_id(id)))
                            .json(&serde_json::json!({ "media": members }))
                            .send()
                            .map_err(not_running)?,
                    )?;
                    members.clear();
                }
                Ok(())
            };
            pan::import::each_picture(
                &source,
                &columns,
                shuffle,
                |p| {
                    let Some(media_type) = image::guess_format(&p.bytes).ok().map(|f| f.to_mime_type()) else {
                        eprintln!("skipped {}: not a picture Pan reads", p.label);
                        skipped.set(skipped.get() + 1);
                        return Ok(true);
                    };
                    let resp = c
                        .post(format!("{base}/{store}/media?if_new=true"))
                        .header(reqwest::header::CONTENT_TYPE, media_type)
                        .body(p.bytes)
                        .send()
                        .map_err(not_running)?;
                    let v = match check(resp) {
                        Ok(v) => v,
                        Err(e) => {
                            eprintln!("skipped {}: {e}", p.label);
                            skipped.set(skipped.get() + 1);
                            return Ok(true);
                        }
                    };
                    let id = v.get("id").and_then(|x| x.as_str()).unwrap_or_default().to_string();
                    let was_there = v.get("already").and_then(|x| x.as_bool()).unwrap_or(false);
                    if was_there {
                        already += 1;
                    } else {
                        stored += 1;
                        let mut fields = serde_json::Map::new();
                        if let Some(t) = &p.title {
                            fields.insert("title".into(), t.clone().into());
                        }
                        if let Some(d) = &p.description {
                            fields.insert("description".into(), d.clone().into());
                        }
                        if !fields.is_empty() {
                            let url = format!("{base}/media/{}/set?store={store}", encode_id(&id));
                            if let Err(e) = check(c.post(url).json(&fields).send().map_err(not_running)?) {
                                eprintln!("{} stored as {id}, but its title and description were not: {e}", p.label);
                            }
                        }
                    }
                    members.push(id);
                    if members.len() >= 500 {
                        add_members(&mut members)?;
                    }
                    if (stored + already) % 100 == 0 {
                        eprintln!("{stored} stored, {already} already there, {} skipped", skipped.get());
                    }
                    Ok(limit.is_none_or(|n| stored < n))
                },
                |label, why| {
                    eprintln!("skipped {label}: {why}");
                    skipped.set(skipped.get() + 1);
                },
            )?;
            add_members(&mut members)?;
            println!(
                "{stored} pictures stored in {store}, {already} already there, {} skipped{}",
                skipped.get(),
                set.as_ref().map(|s| format!("; all in <pan/ImageSet/{s}>")).unwrap_or_default()
            );
            Ok(())
        }
        "export" => {
            let mut limit: Option<usize> = None;
            let mut dry_run = false;
            let mut words = Vec::new();
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--dry-run" => dry_run = true,
                    "--limit" => limit = Some(it.next().and_then(|n| n.parse().ok()).unwrap_or_else(|| usage())),
                    _ => words.push(a.clone()),
                }
            }
            let [from, set, to] = words.as_slice() else { usage() };
            let url = format!("{base}/{from}/imagesets/{}/export", encode_id(set));
            let (mut copied, mut files, mut bytes) = (0usize, 0usize, 0u64);
            let mut skipped = std::collections::BTreeSet::new();
            loop {
                let mut body = serde_json::json!({ "to": to, "dry_run": dry_run });
                if let Some(n) = limit {
                    body["limit"] = n.into();
                }
                let v = check(c.post(&url).json(&body).send().map_err(not_running)?)?;
                let n = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
                let batch = v.get("copied").and_then(|x| x.as_array()).map_or(0, |a| a.len());
                for s in v.get("skipped").and_then(|x| x.as_array()).into_iter().flatten() {
                    let id = s.get("id").and_then(|x| x.as_str()).unwrap_or("?").to_string();
                    if skipped.insert(id.clone()) {
                        eprintln!("skipped {id}: {}", s.get("reason").and_then(|x| x.as_str()).unwrap_or("?"));
                    }
                }
                copied += batch;
                files += n("files") as usize;
                bytes += n("bytes");
                let remaining = n("remaining");
                eprintln!(
                    "{} {copied} so far, {} already there, {remaining} remaining",
                    if dry_run { "would copy" } else { "copied" },
                    n("already")
                );
                if dry_run || remaining == 0 || batch == 0 {
                    break;
                }
            }
            println!(
                "{} {copied} images ({files} files, {:.1} MB) from {from} to {to}; {skipped} skipped",
                if dry_run { "would copy" } else { "copied" },
                bytes as f64 / 1e6,
                skipped = skipped.len()
            );
            Ok(())
        }
        "store" => store_command(&base, &c, &rest),
        // The old name of `pan store list`, kept for scripts.
        "stores" => store_list(&base, &c),
        _ => usage(),
    }
}

/// `pan store list | add | remove`.
fn store_command(base: &str, c: &reqwest::blocking::Client, rest: &[String]) -> Result<()> {
    let Some((verb, args)) = rest.split_first() else { usage() };
    match verb.as_str() {
        "list" => store_list(base, c),
        "add" => store_add(args),
        "remove" => store_remove(args),
        _ => usage(),
    }
}

/// The stores pand serves, the default marked; from the files when pand is
/// not running.
fn store_list(base: &str, c: &reqwest::blocking::Client) -> Result<()> {
    match c.get(format!("{base}/stores")).send() {
        Ok(resp) => {
            let v = check(resp)?;
            for s in v.as_array().into_iter().flatten() {
                let default = s.get("is_default").and_then(|x| x.as_bool()).unwrap_or(false);
                println!(
                    "{}{}  {}",
                    store_id_of(s).unwrap_or_else(|| "?".to_string()),
                    if default { " (default)" } else { "" },
                    s.get("root").and_then(|x| x.as_str()).unwrap_or("?"),
                );
            }
        }
        Err(e) if e.is_connect() => {
            let m = pan::setup::Machine::here()?;
            println!("pand is not running; these are the stores it serves when it starts:");
            for e in &m.served {
                println!("{}  {}", e.id, e.root.display());
            }
        }
        Err(e) => return Err(not_running(e)),
    }
    Ok(())
}

/// Whether a person is at the keyboard: questions are asked only then, and
/// a command run from a script or an agent's shell never waits for one.
fn at_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Ask on the terminal; an empty answer takes `default`.
fn ask(question: &str, default: Option<&str>) -> Result<String> {
    use std::io::Write;
    match default {
        Some(d) if !d.is_empty() => eprint!("{question} [{d}]: "),
        _ => eprint!("{question}: "),
    }
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let line = line.trim();
    Ok(if line.is_empty() { default.unwrap_or("").to_string() } else { line.to_string() })
}

fn confirm(question: &str) -> Result<bool> {
    let a = ask(&format!("{question} [Y/n]"), None)?;
    Ok(a.is_empty() || a.eq_ignore_ascii_case("y") || a.eq_ignore_ascii_case("yes"))
}

/// `--key value` or `--key=value`.
fn flag_value<'a>(arg: &'a str, it: &mut std::slice::Iter<'a, String>, key: &str) -> Option<String> {
    if arg == key {
        return Some(it.next().cloned().unwrap_or_else(|| usage()));
    }
    arg.strip_prefix(key).and_then(|v| v.strip_prefix('=')).map(str::to_string)
}

fn store_add(args: &[String]) -> Result<()> {
    let mut opts = pan::setup::AddOptions::default();
    let (mut dry_run, mut restart) = (false, false);
    let mut path: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if let Some(v) = flag_value(a, &mut it, "--org") {
            opts.org = Some(v);
        } else if let Some(v) = flag_value(a, &mut it, "--name") {
            opts.name = Some(v);
        } else if let Some(v) = flag_value(a, &mut it, "--owner") {
            opts.owners.push(v);
        } else if let Some(v) = flag_value(a, &mut it, "--visibility") {
            opts.visibility = Some(v);
        } else if let Some(v) = flag_value(a, &mut it, "--reader") {
            opts.readers.push(v);
        } else {
            match a.as_str() {
                "--default" => opts.default = true,
                "--dry-run" => dry_run = true,
                "--restart" => restart = true,
                s if s.starts_with("--") => usage(),
                s if path.is_none() => path = Some(s.to_string()),
                _ => usage(),
            }
        }
    }
    let path = std::path::PathBuf::from(path.unwrap_or_else(|| ".".into()));
    let path = if path.is_absolute() { path } else { std::env::current_dir()?.join(path) };
    let m = pan::setup::Machine::here()?;
    let interactive = at_terminal();

    // A new store that is not a soul's: what it is called and who may use
    // it, asked for when a person is there to answer.
    let root = pan::setup::store_root_for(&path);
    let new_folder = !pan::setup::is_soul(&path) && !root.join("pan.yml").is_file();
    let me = soul_names().ok();
    if new_folder {
        if interactive {
            if opts.org.is_none() {
                opts.org = Some(ask("Org (the squad the store belongs to)", me.as_ref().map(|(q, _)| q.as_str()))?);
            }
            if opts.name.is_none() {
                let folder = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
                let guess = Some(folder.as_str()).filter(|f| pan::address::valid_username(f));
                opts.name = Some(ask("Store name", guess)?);
            }
            if opts.owners.is_empty() {
                let mine = me.as_ref().map(|(q, u)| pan::setup::soul_address(q, u));
                let a = ask("Owners besides the machine's owner (soul addresses, comma-separated, - for none)", mine.as_deref())?;
                opts.owners = a.split(',').map(str::trim).filter(|s| !s.is_empty() && *s != "-").map(str::to_string).collect();
            }
            if opts.visibility.is_none() {
                opts.visibility = Some(ask("Visibility (private, shared or public)", Some("private"))?);
            }
            if opts.visibility.as_deref() == Some("shared") && opts.readers.is_empty() {
                let a = ask("Shared with (soul or squad addresses, comma-separated)", None)?;
                opts.readers = a.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
            }
        } else if opts.owners.is_empty() {
            // From a script or an agent's shell: the soul running it owns it.
            if let Some((q, u)) = &me {
                opts.owners.push(pan::setup::soul_address(q, u));
            }
        }
    }

    let plan = pan::setup::plan_add(&path, &opts, &m)?;
    if plan.already {
        println!("{} is already served from {}; nothing to do.", plan.id, plan.root.display());
        return Ok(());
    }
    let kind = match plan.kind {
        pan::setup::Kind::Soul => "a soul's store, named by its .lex/repo.yml",
        pan::setup::Kind::Folder => "a store named by its own pan.yml",
    };
    println!("{}: {kind}, at {}", plan.id, plan.root.display());
    if !plan.root.is_dir() {
        println!("  make the folder");
    }
    if let Some(text) = &plan.pan_yml {
        println!("  write pan.yml:");
        for l in text.lines() {
            println!("      {l}");
        }
    }
    if let Some((file, line)) = &plan.gitignore {
        println!("  add {line} to {}, so its media stays out of git", file.display());
    }
    match &plan.list {
        Some(p) => println!("  list {} in {}", p.display(), m.config_file.display()),
        None if !plan.root.is_dir() => println!("  nothing to list: the shared registry has this soul, and pand serves it once .pan exists"),
        None => {}
    }
    if plan.set_default {
        println!("  make it the default store");
    }
    if plan.soul_unignored {
        println!("  WARNING: this repo does not ignore .pan/_ignore/, so its media would enter git. Run `git lex kit-update` in it first.");
    }
    if dry_run {
        println!("(dry run: nothing was changed)");
        return Ok(());
    }
    if interactive && !confirm("Go ahead?")? {
        println!("Nothing was changed.");
        return Ok(());
    }
    for line in pan::setup::apply(&plan, &m)? {
        println!("{line}");
    }
    open_after_change(restart)
}

fn store_remove(args: &[String]) -> Result<()> {
    let mut restart = false;
    let mut id = None;
    for a in args {
        match a.as_str() {
            "--restart" => restart = true,
            s if s.starts_with("--") => usage(),
            s if id.is_none() => id = Some(s.to_string()),
            _ => usage(),
        }
    }
    let Some(id) = id else { usage() };
    let m = pan::setup::Machine::here()?;
    let line = pan::setup::plan_remove(&id, &m)?;
    println!("take {line} off {}; the store's folder and everything in it stay", m.config_file.display());
    if at_terminal() && !confirm("Go ahead?")? {
        println!("Nothing was changed.");
        return Ok(());
    }
    pan::setup::apply_remove(&line, &m)?;
    println!("{id} is no longer listed");
    open_after_change(restart)
}

/// pand reads its stores when it starts: restart it, or say how.
fn open_after_change(restart: bool) -> Result<()> {
    let running = std::process::Command::new(pand_path())
        .args(["daemon", "status"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !running {
        println!("pand is not running; it picks this up when it starts (pan daemon start).");
    } else if restart {
        let ok = std::process::Command::new(pand_path()).args(["daemon", "restart"]).status()?.success();
        if !ok {
            bail!("pand did not restart; see `pan daemon status`");
        }
    } else {
        println!("pand picks this up at its next start: pan daemon restart (or pass --restart).");
    }
    Ok(())
}

/// The pand installed beside this pan, or the one on the PATH.
fn pand_path() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .map(|p| p.with_file_name("pand"))
        .filter(|p| p.exists())
        .unwrap_or_else(|| std::path::PathBuf::from("pand"))
}


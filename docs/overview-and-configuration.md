# Pan — overview and configuration

Pan is a media store. It keeps media files, writes what it knows about each
file into the file's own XMP metadata, describes every file in a graph, and
searches by graph pattern and by vector similarity. It can fill in metadata
by calling models (a caption, an embedding, a pose, regions, depth, faces),
but it does not decide what those models should be asked. That comes from
configuration and from the ontology.

Two programs, one crate:

- `pand` — the daemon. One per machine. The only thing that writes to a store.
- `pan` — the command line. A client of `pand`. Never touches a store directly.

Terms used below:

- A **store** is one folder holding media, a graph and vector indexes.
- A **stage** is one kind of model output: `caption`, `embed`, and so on.
- A **record** is what one stage wrote about one image.
- An **id** is written `<pan/Image/k7m2p9x4>`. It is the short form of the
  thing's address (IRI) in the graph. The last part alone, `k7m2p9x4`, is
  the bare id.

## Install

```sh
git clone https://github.com/subtexture-org/pan.git && cd pan
cargo install --path . --locked        # installs pand and pan
```

You need a Rust toolchain. Storing video also needs `ffmpeg` on the `PATH`.

## The `pand` commands

`pand` takes no flags. Everything it can be told is in its config file.

| Command | What it does |
|---|---|
| `pand` | Start in this terminal and run until ctrl-c. If a `pand` is already running it starts nothing, says which process that is, and exits. |
| `pand restart` | Stop every `pand` on this machine, then start in this terminal. Each running `pand` is asked to stop and given five seconds before it is killed. Use it after installing a new build or changing the config. |
| `pand start` | Exactly the same as `pand restart`. |
| `pand stop` | Stop every `pand` on this machine and start nothing. |
| `pand daemon run`, `start`, `stop`, `restart`, `status [--json]` | The five verbs every daemon of the Subtexture stack takes. `run` is `pand` alone. `start` runs `pand` in the background and returns once it answers; if one is already answering it does nothing. `restart` stops every `pand`, then starts one in the background. `status --json` prints the health answer as JSON and exits 1 when no `pand` answers. `pan daemon …` does the same. |
| `pand config-toml <file>` | Print a YAML config file as the same settings in TOML. Comments are not carried over. |
| `pand status` | Say whether a `pand` is running, its version, how long it has been up, and for each store how many images it holds and how far each stage has got. Exits 0 when `pand` is answering, 1 otherwise. |
| `pand check-config [file]` | Read a config file and say whether `pand` would accept it. Changes nothing and works whether or not `pand` is running. Without `[file]` it checks the config file `pand` would read. |
| `pand rename-property <org/store> <from> <to>` | Rename one of Pan's own properties in everything one store holds. See [Maintenance](#maintenance). |
| `pand move-addresses <org/store>` | Rewrite one store's addresses to begin with its squad and user. See [Maintenance](#maintenance). |
| `pand purge <org/store> [--rejected] [--dry-run]` | Empty the trash and rewrite the graph and indexes so nothing removed leaves a trace; with `--rejected`, remove every rejected image first. See [Maintenance](#maintenance). |
| `pand help` | Print every command. `pand --help` and `pand -h` do the same. |

The daemon's log is printed in the terminal that started it and appended to
`~/.pan/logs/pand.log`.

## The `pan` commands

`pan` talks to a running `pand`. Run `pan` alone for its full help.
`<org/store>` names a store the way `pan store list` lists it; without it a
command uses the default store. `<pan/Video/id>` works wherever
`<pan/Image/id>` does, except for `pan redo`.

| Command | What it does |
|---|---|
| `pan put [<org/store>] <file> [key=value …]` | Store an image or a video. Each `key=value` sets a field on it once it is in, the same as `pan set`. Prints the new id. |
| `pan info <id>` | Every fact the graph holds about it. |
| `pan state <id>` | Which stages have run for it and which are pending. |
| `pan set <id> key=value …` | Set fields. See [Setting facts by hand](#setting-facts-by-hand). |
| `pan unset <id> key …` | Remove fields. |
| `pan redo <id> <stage>` | Run one stage again for one image. |
| `pan sparql [<org/store>] "<sparql>"` | Run SPARQL against one store's graph. `pan:` is declared for you. |
| `pan query ['<id>' [name=value …]]` | Run a stored query by its id. Alone, list them. |
| `pan store list` | List the stores `pand` serves, with the default marked. |
| `pan store add [<path>] [--org …] [--name …] …` | Set a store up and have `pand` serve it. See [Setting up a store](#setting-up-a-store). |
| `pan store remove <org/store>` | Stop serving a store. Its folder is left as it is. |
| `pan imageset create [<org/store>] [<id>] "<description>"` | Start a set of images. |
| `pan imageset set <set id> title="…" createdDate=<date> description="…"` | Change a set's title, date or description. |
| `pan imageset list [<org/store>]` | The sets in one store. |
| `pan imageset show <set id>` | A set's facts and the images in it. |
| `pan imageset add <set id> <image id>` | Put an image in a set. |
| `pan imageset remove <set id> <image id>` | Take an image out of a set. |
| `pan imageset delete <set id>` | Destroy a set. |
| `pan videoset …` | The same seven commands for sets of videos. |
| `pan delete-plan <id> …` | What deleting each one would move to the trash. Changes nothing. |
| `pan delete <id> …` | Delete images or videos. They move to the trash. |
| `pan trash list [<org/store>]` | What is in the trash; every store when none is named. |
| `pan trash restore <id> …` | Bring deleted media back. |

`pan query` runs stored queries, which are documents kept by git-lex. It
must be run inside a git-lex soul repository, and it fetches the query from
`gitlexd` (at `GITLEXD_URL`, else the `gitlex` port in the `[ports]` table of
`~/.config/subtexture/config.toml`, else `http://127.0.0.1:7401`). It runs only
queries whose service is `pan`. On a standalone install, use `pan sparql`.

## Stores

A store is one folder. Media goes in with `pan put <file>` and is copied
into the store's media root. Everything Pan derives sits beside it, by media
kind, then by what the file is.

```
<media root>/                          the store's media, one folder per media kind
├── image/
│   ├── img/                           pixels: the pictures and their renditions
│   │   ├── original/YYYY/MM/DD/       what arrived, when it was not PNG; kept, never read again
│   │   ├── source/YYYY/MM/DD/         the image: always PNG, XMP written in, what every stage reads
│   │   └── jpg/YYYY/MM/DD/            derived JPEG sizes, named by long edge; the thumbnail is _512
│   └── enrichment/                    model output: records about the picture
│       ├── caption/YYYY/MM/DD/        one N-Quads record per model run, the raw answer inside
│       ├── segment/YYYY/MM/DD/        regions per noun (bbox, polygon, score), plus the server's answer as .json
│       ├── pose/YYYY/MM/DD/           keypoints per person, plus an overlay image
│       ├── depth/YYYY/MM/DD/          one depth map per image, plus the server's answer as .json
│       ├── face/YYYY/MM/DD/           one record per face and one .npy per face, plus the server's answer as .json
│       └── embed/YYYY/MM/DD/          one .npy per image per vector model, plus the details as .json
└── video/
    └── img/
        ├── source/YYYY/MM/DD/         the video as delivered
        └── jpg/YYYY/MM/DD/            its first frame, as the thumbnail

<store root>/                          the store itself
├── pan.yml                            optional: the store's org and name
└── _ignore/
    ├── ImageSet/                      one N-Quads file per set of images
    ├── VideoSet/                      one N-Quads file per set of videos
    ├── oxigraph/                      the graph: every fact about every file
    ├── hnsw/<model>/                  the vector index, one per model
    ├── trash/<id>/                    deleted media, until it is removed for good
    └── media/                         the media root, when no media volume is configured
```

Without a media volume, the media root is `<store root>/_ignore/media/`.
When `media_volume` is set in `config.yml`, the media root is
`<media_volume>/<org>/<store>/pan/`. The full layout, with the naming rules,
is in `docs/file-layout.md`.

The source image is always PNG. A JPEG, WebP, GIF or TIFF that arrives is
converted once, and the bytes as delivered are kept under `img/original/`.

The file name of a stored image is `<local date>-<local time>-<id>.<ext>`,
for example `20260907-043526-abcd2345.png`. The id is the last eight
characters before the extension and is the same id the graph uses:
`<pan/Image/abcd2345>`.

Every Pan id, of media or of a set, is letters, digits, `-` and `_`, 1 to
200 characters. pand generates media ids from lowercase letters and the
digits 2 to 7, and refuses any id outside that set wherever one is given.

### How a store is named

Every store has an org and a name. Together, `org/name`, they are the
store's id: what the routes, the logs, `pan store list` and the folder on a
media volume call it. Ids must be unique on a machine.

- A **plain folder** takes its org from `org:` and its name from
  `storage_id:` in its own `pan.yml`. Each is `default` when not written, so
  a Pan set up on its own serves `default/default` with no `pan.yml` at all.
  Each may use letters, digits, `-` and `_`. An org cannot be the first word
  of one of `pand`'s own routes (`health`, `media`, `search` and so on).
- A **git-lex soul repository** (a folder containing `.git`) keeps its store
  at `<repo>/.pan`. Its org is the `squad:` and its name the `username:` in
  the repository's `.lex/repo.yml`. A repository missing either is refused
  at start.

### Addresses

Every address in a store begins with the store's root. A soul's store has
the root `https://subtexture.org/{squad}/{user}/`, and a plain folder whose
`pan.yml` names an org and a name has `https://subtexture.org/{org}/{name}/`,
when both are lower-case letters and digits with at least one letter after
`f`. The standalone store, `default/default`, and any store whose names
cannot be a root, has the root `https://subtexture.org/`, so an image is
`https://subtexture.org/pan/Image/abcd2345`. The short form `<pan/Image/abcd2345>`
is relative to the store's root and is what the commands, the HTTP answers
and the XMP in the files use.

### Setting up a store

`pan store add [<path>]` sets a store up and lists it for `pand`; the path
is the current folder when left out. What it does depends on the folder:

- **A soul repository** (`.git` and `.lex/repo.yml`): the store is
  `<repo>/.pan`, named by the repository. Its access rules stay in
  `.lex/repo.yml`, which git-lex keeps, so `--org`, `--name` and the access
  flags are refused. On a Subtexture machine a soul in the shared registry
  needs nothing more than its `.pan` folder; any other soul is listed in
  `pand`'s config.
- **A folder that already holds a store** (a `pan.yml`, or a folder named
  `.pan`): it is listed as it is.
- **Any other folder**: a new store at `<folder>/.pan`, with a `pan.yml`
  naming its org and name and who may use it, listed in `pand`'s config.

| Flag | What it sets |
|---|---|
| `--org <squad>` and `--name <store>` | A new store's org and name. Lower-case letters and digits, with at least one letter after `f`, so the store gets its own root. |
| `--owner <soul address>` | A soul who may read and write it, as its own soul would. Repeat for more. The machine's owner always may. |
| `--visibility private\|shared\|public` | Who may read it; `private` when not given. |
| `--reader <address>` | A soul or squad a shared store is shared with. Repeat for more. |
| `--default` | Make it the store commands use when none is named. |
| `--dry-run` | Print what it would do and change nothing. |
| `--restart` | Restart `pand` afterwards so it serves the store at once. |

Run at a terminal, it asks for anything a new store still needs, and asks
before changing anything. Run from a script or an agent's shell, it never
waits for an answer: a missing org or name stops it with the flag to pass,
and the owner is the soul the command runs in. When the folder is inside a
git repository whose `.gitignore` does not already keep the store's media
out, it adds the line. In a soul's repository that is `git lex kit-update`'s
job, so it warns instead.

`pand`'s config is edited in place, with every comment kept and a copy of
the old file left beside it. The changed file is checked before it is
written. `pand` reads its stores when it starts, so the store is served
after `pan daemon restart`, or at once with `--restart`.

`pan store remove <org/store>` takes the store's line off `pand`'s config.
Its folder and everything in it stay. The default store cannot be removed,
and a soul `pand` serves through the shared registry is taken out with
`subtexture store remove`.

### What is written into the file

The image's XMP carries everything Pan knows about it under the `pan`
namespace: id, creation time, path, type, the source file it was made from,
size, the short and long captions, the scene objects, the scene fields, the
thumbnail, and one reference per model run. What a producer wrote into the
file before it arrived is kept untouched, and its statements load into the
graph as written. (A *producer* is whatever program made the file and
delivered it.)

Four `pan` fields a producer may write are honoured on arrival. Every other
`pan` statement in an arriving file belongs to a previous store and stays
out.

- `pan:relatedToId` names what the image belongs to, for example a set. A
  `pan:relatedToId` naming `<pan/ImageSet/id>` that does not exist yet makes
  the set, with that id, as the image lands.
- `pan:mediaCreatedDate` says when the media itself was made.
- `pan:renderRequestDate` says when a generated image's render was asked
  for.
- `pan:punctumSteered` says whether Punctum steered the render: `true`, or
  `false` for a plain render. The steering settings themselves stay in the
  render request the file carries.
- `pan:renderModel` names the exact model that rendered the media, as the
  render server named it: a checkpoint or repo id, not a family name.
- `pan:renderPrompt` is the prompt the render was sent. Pan stores the text
  exactly as the XML parser reads it: nothing is trimmed or normalised. XML
  itself turns a raw carriage return into a newline, so a producer that wants
  one kept writes it as `&#13;`.

Each date is RFC3339 with its zone, at most one per file. A file whose value
is not such a date is refused whole.

A producer can also add statements to an image that is already stored:
`POST /pan/media/{id}/xmp` with `rdf:Description` elements as the body and
`Content-Type: application/rdf+xml`. They are read with the rules above,
appended to the file's XMP beside the Descriptions already there, and loaded
into the graph. Nothing a producer wrote earlier is edited. A `pan` field a
producer may not write is refused by name, and a second
`pan:mediaCreatedDate` is refused whole.

## Pan with git-lex and Subtexture

One `pand` per machine serves every store on it. In the Subtexture stack
each agent has its own store inside its soul repository, and one daemon
serves all of them with one set of model endpoints. git-lex and Syrinx reach
a store's graph through its SPARQL route. None of this is needed to run Pan
on its own.

## Configuration

### File locations

| File | Scope | What it is for |
|---|---|---|
| the config file (below) | this machine | the daemon: port, the stores it serves, the media volume, model endpoints, retention |
| `prompts/<name>` beside the config file | this machine | prompt text, one plain-text file per prompt; the config names the file |
| `~/.config/pan/logs/calls/YYYY-MM-DD.jsonl` | this machine | the model-call log: one JSON line per call, by local day |
| `~/.config/pan/ontology/pan.ttl` | this machine | the ontology the running `pand` was built with, rewritten at every start; read it, do not edit it |
| `~/.config/pan/ontology/subtexture.ttl` | this machine | the base ontology `pan.ttl` stands on, written beside it |
| `~/.pan/logs/pand.log` | this machine | the daemon's log |
| `<store>/pan.yml` | one store | the store's org and name |
| `<store>/_ignore/` | one store | the graph, the vector indexes, the sets, the trash; never edited by hand |

### The daemon file

`pand` reads one config file, the first of these that exists:

1. `~/.config/subtexture/pan/config.toml`, on a machine that has the
   Subtexture configuration folder: Pan as part of the stack.
2. `~/.config/pan/config.toml`: Pan installed alone.
3. `~/.config/pan/config.yml`: the older YAML file, still read.

`pand help` names the file in use. TOML and YAML carry the same keys, and
`pand config-toml <file>` prints a YAML file as TOML. The examples here are
YAML; in TOML a stage is a table, `[models.caption]`, and the stores are
`stores = ["~/.pan"]`.

On a Subtexture machine the stores need not be listed. `pand` also serves
every repo in the shared `~/.config/subtexture/stores.toml` that already
holds a `.pan` folder. A repo with no `.pan` folder is left alone, so `pand`
never starts a store in a repo that did not ask for one. To start a store in
a new repo, list its folder under `stores` once.

`config.example.yml` in the repository is a complete, commented example.

```yaml
stores:                                  # every store this daemon serves
  - ~/.pan
  - /home/me/photos-store
default: ~/.pan                          # where `pan put <file>` lands when no store is named
media_volume: /mnt/media/pan             # optional
port: 7403
backfill_since: "2026-09-07T04:15:45-07:00"   # optional
enrich_priority: [org/store]                  # optional
enrich_skip_picked: false                     # optional
log_keep_days: 30
trash_keep_days: 30
models:
  caption:
    url: http://127.0.0.1:7406/percept/vlm
    model: qwen3-8-27b
    prompt: full-caption.default.md
    extra_body:
      max_tokens: 1024
    adaptive: true
  embed:   { url: http://127.0.0.1:7406/percept/embed, model: qwen3-vl-embedding-2b }
  pose:    { url: http://127.0.0.1:7406/percept/pose, model: rtmw-x-l }
  segment: { url: http://127.0.0.1:7406/percept/segment, model: sam3, always: "person, face", enabled: false }
```

A missing config file means one store at `~/.pan`, port 7403 and no model
stages. A key `pand` does not know stops it at start. `pand` listens on
`127.0.0.1` only.

Top-level keys:

| Key | Default | Meaning |
|---|---|---|
| `stores` | `[~/.pan]` | The store folders. A leading `~/` is expanded. |
| `default` | the first store listed | The store that takes a request naming no store. Written as one of the `stores` entries, or as the store's `org/name`. |
| `media_volume` | none | A folder for every store's media: the media root becomes `<media_volume>/<org>/<store>/pan`. Without it each store keeps its media in its own `_ignore/media`. |
| `port` | `7403` | The HTTP port. On a Subtexture machine `pan` in the `[ports]` table of `~/.config/subtexture/config.toml` comes first. |
| `models` | none | One block per stage, described below. |
| `backfill_since` | none | An RFC3339 date. Images created before it are never sent to a stage. Without it every image is. |
| `enrich_priority` | none | Stores (`org/name`) every stage finishes first. While a listed store has an image waiting for a stage, that stage sends nothing for the other stores. Without it every store takes turns. |
| `enrich_skip_picked` | `false` | Leave images marked `pan:isPicked true` out of every stage, as rejected images always are. Set back to `false` and they are pending again. |
| `log_keep_days` | `30` | Days of model-call log files kept. Older files are removed at start and once a day. `0` is refused. |
| `trash_keep_days` | `30` | Days a deleted item stays in the trash before `pand` removes it from disk. |
| `identity` | none | Who says who a caller is. See [Who is calling](#who-is-calling). |

### Stages

A block under `models:` is named for its stage. Any other name is refused.

| Stage | Calls a server | Writes | Waits for |
|---|---|---|---|
| `caption` | yes, OpenAI chat completions | a Caption record, and the fields its answer declares | nothing |
| `embed` | yes | an Embedding record and a vector built from the pixels and the captions | the image's long caption |
| `dino` | yes | an Embedding record and a vector built from the pixels alone | nothing |
| `embed-8b` | yes | an Embedding record and a vector built from the pixels and the captions, by a second, larger model, in an index of its own | the image's long caption |
| `siglip2` | yes | an Embedding record and a vector built from the pixels alone, by a model that also embeds text, so its index can be searched by text | nothing |
| `iqa` | yes | an Embedding record and the quality model's feature vector; its score is kept in the answer beside the record | nothing |
| `pose` | yes | one Pose record per person, and a skeleton overlay | nothing |
| `segment` | yes | one Region record per thing outlined | the caption's scene objects |
| `depth` | yes | one Depth record and a depth map | nothing |
| `face` | yes | one Face record and one identity vector per face | nothing |
| `face-affect` | yes, the face server with `affect=true` | a vector describing the main face's expression | `face` |
| `color-light` | no | 48 numbers on colour and light | `segment` |
| `pose-geo` | no | 48 numbers on framing, head angle, posture and depth | `pose`, `face`, `depth`, `segment` |
| `face-primary` | no | the main face's identity vector, filed under the image's id | `face` |

The last three are worked out by `pand` itself from records it already
holds. Their blocks take no `url`. A stage that waits for another stage is
refused at start when that other stage has no block.

Four stages have a fixed `model:` name, because the name stands for a recipe
in `pand`'s own code:

| Stage | `model:` |
|---|---|
| `color-light` | `color-light-craft-v1` |
| `pose-geo` | `pose-depth-geo-v1` |
| `face-primary` | `buffalo-l-primary-v1` |
| `face-affect` | `face-affect-v1` |

Keys in a stage block:

| Key | Applies to | Meaning |
|---|---|---|
| `url` | stages that call a server | Where the stage's requests go. Required for those stages, refused on the others. |
| `model` | all | The model's name. Required. See below. |
| `enabled` | all | `false` keeps the stage declared but never run. Default `true`. Turning it back on picks up every image that has no record from this model. |
| `auth` | stages that call a server | The value of the `Authorization` header sent with each request, for example `Bearer abc123`. Absent: no header. |
| `adaptive` | stages that call a server | How many requests are open at once. Default `false`. See [How requests are sent](#how-requests-are-sent). |
| `min_open` | stages that call a server | The fewest requests kept open. With `adaptive` the count starts here and never goes lower; without it, exactly this many stay open. Use it when servers behind one address answer at very different speeds. Default 1. |
| `redo_before` | `embed`, `embed-8b` | An instant with its offset (`2026-01-31T08:00:00-08:00`). Every vector this stage made before it is made again, newest image first, and the new vector replaces the old one. The old vector stays, and stays searchable, until then. Use it when what the embedding is made from changes. Absent: nothing is made again. |
| `prompt` | `caption` | The name of a file in `~/.config/pan/prompts/`. Required for the caption stage. |
| `extra_body` | `caption` | A mapping merged as written into the top level of the chat-completions request. Use it for provider settings such as `max_tokens` or `chat_template_kwargs`. |
| `always` | `segment` | Nouns asked for on every image, added to the ones the caption listed. `always: person, face` and `always: [person, face]` mean the same. |
| `min_confidence` | `segment` | The score a region must reach. Default `0.4`. |
| `polygon_verts` | `segment` | How many vertices each outline is reduced to. Default `16`. |

**The model name.** `model:` is sent to the caption server as written. Pan
labels its records, file names and indexes with a form of it that is safe in
a file name: the part after the last `/`, in lowercase, with every run of
other characters turned into one dash. `qwen3-8-27b` stays as it is, and a
provider-style name such as `vendor/Some.Model-2B` is labelled
`some-model-2b`. The label is also the name of the stage's vector index.
Writing the label itself keeps the config and the records the same.

**Prompts.** Prompts live in one flat folder, `~/.config/pan/prompts/`. A
name ending `.default.md` is one Pan ships: `pand` writes it at start and
rewrites it when a new build carries a new text. Pan ships one,
`full-caption.default.md`. Every other name is yours and Pan never writes
it. To change a prompt, copy it under a name of your own and put that name
in `prompt:`. A `prompt:` line that names no readable file, or an empty
file, stops `pand` at start.

### How requests are sent

Each stage has one address. A stage looks at one store at a time, takes the
newest pending images first, and rests five seconds when nothing is pending.
Stages run independently, so a slow or stopped stage delays no other.

- **Without `adaptive`** (the default), a stage keeps one request open: it
  sends an image, waits for the answer, saves it, and sends the next. A
  server needs no queue to serve Pan.
- **With `adaptive: true`**, `pand` finds for itself how many requests to
  keep open at the address. It starts at one and measures answers per
  second. From time to time it opens more; if answers come back faster the
  extra requests stay, and if not they are taken back. It also tries one
  fewer and keeps that when nothing is lost. An answer of `429` or `503`
  takes one request off at once; that slot rests for the time the server's
  `Retry-After` header asks (five seconds without one, five minutes at
  most), and the image is asked for again. No number is configured.

When a call fails:

| What happened | What `pand` does |
|---|---|
| `pand` cannot connect to the server, or it answers `429` or `503` without `adaptive`, or any other `5xx` | The whole stage waits five seconds, then twice as long each time this repeats, up to five minutes. A `Retry-After` header can make the wait longer, never shorter. An answer for an image (recorded, or a `4xx`) starts the count again. The image is asked again. |
| `402` | The provider account is out of credit. The whole stage waits ten minutes. |
| The answer names a different model than the config (`dino`, `embed-8b`, `siglip2`, `iqa`, `face-affect`) | Nothing is written. The whole stage waits ten minutes. |
| The call connects and is then cut off or runs out of time, or the answer is unreadable | That image waits ten minutes and is asked again. The stage's other calls go on. |
| `422` or another `4xx` | The same: the image waits ten minutes and is asked again. The log marks it `terminal`. |

Nothing is given up for good. A fixed config or a repaired server clears
every failure without a restart. A single call times out after 15 minutes.

### The model-call log, `~/.config/pan/logs/calls/`

Every call `pand` makes to a model writes one JSON line to the file for the
current local day. The line holds what happened, never what was sent or
said: no image bytes, no answer text.

```json
{"time":"2026-09-16T10:42:07.318-07:00","store":"mysquad/alice","id":"abcd2345","stage":"caption","model":"qwen3-8-27b","url":"http://127.0.0.1:7406/percept/vlm","request_bytes":812344,"status":200,"latency_ms":9412,"response_bytes":3120,"outcome":"recorded","error":null,"finish_reason":"stop","prompt_tokens":1800,"completion_tokens":240}
```

- `status` is the HTTP status, or null when no answer came back at all.
- `request_bytes` is the payload (image plus text or JSON body), not the
  wire size.
- `outcome` is one of `recorded` (the answer was written), `busy` (an
  adaptive stage was told `429` or `503`), `unreachable` (`pand` could not
  connect to the server), `quota` (`402`), `wrong-model` (the answer named another
  model), `transient` (any other failure that is retried) and `terminal`
  (the server refused the request itself).
- `finish_reason`, `prompt_tokens` and `completion_tokens` come from a
  chat-completions answer. They are null for other stages.

A count of a day's recorded calls per stage:

```sh
jq -r 'select(.outcome=="recorded") | .stage' ~/.config/pan/logs/calls/2026-09-16.jsonl | sort | uniq -c
```

A log write that fails is one warning in the daemon log. It never stops a
stage.

### How a model answer becomes metadata

The caption prompt asks the model for one JSON object whose keys are Pan
property names: `shortCaption`, `longCaption`, `sceneObjects` (a list), and
the scene fields (`sceneCamera`, `sceneLocation` and the rest). Pan writes
them onto the image, in the graph and in the XMP. A key the ontology does
not declare is dropped with a warning and the rest is stored. An answer that
is not a JSON object leaves the image pending. The model's raw answer is
kept verbatim in the caption record beside the image.

The caption model is sent pixels only: a JPEG copy of the image with no
metadata.

The order of the stages follows from the data. Segmentation is prompted with
`sceneObjects`, and the embedding is built from the image together with its
two captions, so both wait
until the caption stage has written its fields.

An image carries `pan:enrichmentCompleteDate` once every enabled stage has a
record for it.

## Setting facts by hand

Three facts on an image usually come from a person: a star rating, a pick,
and a reject. They are written onto the image like every other fact, into
the graph and into the file's XMP, so a rating travels with the file.

```sh
pan set   '<pan/Image/k7m2p9x4>' rating=4 isPicked=true
pan unset '<pan/Image/k7m2p9x4>' rating
```

| property | value | meaning |
|---|---|---|
| `rating` | whole number 0 to 5 | star rating |
| `isPicked` | `true` or `false` | a pick |
| `isRejected` | `true` or `false` | a reject. No stage is run on a rejected image; set it back to `false` and the stages pick it up again. |

Setting overwrites: an image has at most one of each. Over HTTP the same
request is `POST /pan/media/{id}/set` with one JSON object keyed by property
name, and `POST /pan/media/{id}/unset` with a list of names. Any property
`pan.ttl` declares on an image can be set the same way, including the
captions and scene fields the caption stage writes. `pand` checks every key
against `pan.ttl` before writing anything. A name the ontology does not
declare is refused with the list of what it does declare, and a value
outside the declared range (a rating of 6, a pick of `yes`) is refused
naming the expected type.

### Links

One key is a link and not a value: `relatedToId`. Its value is a reference
to another thing in the same store, `<pan/ImageSet/id>`, `<pan/Image/id>` or
`<pan/Video/id>`. Setting it adds the link and leaves the links already
there, because an image holds several: one per set it is in, one per image
it was made from. A link to a set is set membership, the same edge
`pan imageset add` writes, with the same rules. Unsetting names the one link
to drop. A bare `relatedToId` is refused, since it would take the image out
of every set at once.

```sh
pan set   '<pan/Image/k7m2p9x4>' relatedToId='<pan/ImageSet/portraits>'
pan set   '<pan/Image/k7m2p9x4>' relatedToId='<pan/Image/abcd2345>'   # made from this one
pan unset '<pan/Image/k7m2p9x4>' relatedToId='<pan/Image/abcd2345>'
```

A reference to something outside Pan is the producer's to write: in the
file's XMP before delivery, or afterwards with `POST /pan/media/{id}/xmp`.
The set route refuses it and says so.

### Render fields

`pan:renderPrompt` holds the prompt that asked for a generated image or
clip, as a person or agent gave it. `pan:renderRequestInformation` is the
generator's own request record, verbatim, when the file carries one.
`pan:renderRequestDate` is when the render was asked for. It is distinct
from `mediaCreatedDate` (when the file was made) and `createdDate` (when it
reached Pan).

A producer that hands over a bare file sets the file and its fields in one
command:

```sh
pan put photo.jpg renderPrompt="a 50mm medium shot of ..." renderRequestDate=2026-11-12T09:14:02-08:00
```

The file goes in first, then the fields. A JPEG's own XMP is not read on the
way in: the file is converted to PNG and only a PNG's packet is loaded. So
this is the way a bare JPEG's fields reach Pan.

### Titles

Anything Pan stores can carry a title: one short line of text naming the
thing for a person. It is `pan:title`. It is never required and `pand` never
makes one up.

- On an image or a video: `pan set '<pan/Image/id>' title="Low tide, north
  jetty"`, or `title` in the body of `POST /pan/media/{id}/set`. It is
  written into the file's XMP like every other field.
- On a set: `title` in the body of `POST /pan/imagesets` or
  `POST /pan/videosets` when the set is made, or later with
  `pan imageset set '<pan/ImageSet/id>' title="..."` and
  `POST /pan/imagesets/{id}/set`. An empty title removes it. A set's title
  is one line; a line break is refused.

A title does not replace the id. The id is the address; the title is what a
person reads.

## Running one stage again for one image

```sh
pan redo '<pan/Image/k7m2p9x4>' embed
```

This forgets that stage's result for that image: the reference, its records,
the files they name (record, server reply, vector, depth map, overlays), the
vector index entries, and the completion date. The image's XMP is rewritten
without the reference, and the stage picks the image up again on its next
pass. The caption's own fields stay on the image when another stage is
redone; redoing `caption` replaces them when the new caption lands. Over
HTTP: `POST /pan/media/{id}/redo` with `{"stage": "embed"}`. The stage is
any name from the [stages table](#stages). For a stage that writes a vector,
the stage must be in `config.yml`, so `pand` knows which model's vector to
forget.

## Sets

A set is a named group of media. An `ImageSet` takes images only and a
`VideoSet` videos only. A set carries its id, an optional title, an optional
description and a created date. It keeps no member list: membership is
`pan:relatedToId <pan/ImageSet/id>` on the member, written into the member's
file and the graph.

A set's id is its readable name:

```sh
pan imageset create portraits "Portraits worth keeping"     # makes <pan/ImageSet/portraits>
pan imageset create "A set with a random id"
pan imageset create mysquad/alice portraits "In a named store"
```

Over HTTP the same is `{"id": "...", "description": "...", "title": "..."}`
to `POST /pan/imagesets` or `POST /pan/{org}/{store}/imagesets`, and
`/videosets` the same way. The id is letters, digits, `-` and `_`, 1 to 200
characters, and must not already be a media id or a set of either kind. A
taken id is answered 409, a malformed one 400, and nothing is written.
Without an id the set gets a random eight-character one. On the command line
a store comes first; a store in the id's place is refused by name.

A set's title, created date and description can be changed after it is made:

```sh
pan imageset set '<pan/ImageSet/portraits>' createdDate=2026-11-04T18:30:00-08:00 description="..."
```

or `POST /pan/imagesets/{id}/set` with any of `title`, `createdDate` and
`description`. The date is RFC3339 with a zone. The members are not touched
and the id does not change. An empty description removes it. Any other key
is refused.

A set is destroyed with `pan imageset delete '<pan/ImageSet/id>'`, or
`DELETE /pan/imagesets/{id}`. Every member's link to the set is removed, in
the graph and in the member's file, and the set's node and file are deleted.
The answer lists the members that were unlinked. There is no undo, so the
command says what it is about to do and asks for the set id to be typed back
first.

`pan videoset` has the same commands over `/videosets`. A clip's link to the
still it was made from is a plain `relatedToId='<pan/Image/id>'`.

## Video

An MP4 or MOV delivered to `POST /pan/media` with `Content-Type: video/mp4`
or `video/quicktime` becomes a `pan:Video`, id `<pan/Video/id>`, stored as
delivered under `video/img/source/`. Nothing is converted. `pand` reads the
file's own header for `pan:duration` (seconds), `pan:frameRate` (frames per
second), `pan:width` and `pan:height`. The thumbnail is the first frame,
taken with `ffmpeg`, the one outside tool video needs on the machine.
Without `ffmpeg` the video is stored with no thumbnail. A file that calls
itself video and does not begin like an MP4 or MOV is refused whole.

Pan's XMP block goes into the video as the last box of the file, in the
`uuid` box XMP readers look for. Setting a rating, a flag, a description or
a `relatedToId` rewrites that one box in place; the picture data is never
touched. Whatever XMP the file arrived with stays beside Pan's block and its
facts land in the graph, as for images. One shape is refused: a file whose
XMP box sits before other boxes, since growing it would move the picture
data. Move the box to the end (exiftool does this) and deliver again.

`GET /pan/media/{id}` streams the file and honours a `Range` header,
answering `206` with `Content-Range`, which is how a browser's player seeks.
Videos do not go through the stages.

### Importing many pictures

`pan import <org/store> <folder|file.parquet>` puts many pictures in a
store. A folder is walked for images (png, jpg, jpeg, webp, gif, tif,
tiff) in name order, hidden files left out. A `.parquet` file, or a folder
holding any, is read row by row, as Hugging Face datasets ship: the image
column (`--image`, default `image`) holds the picture as bytes or as a
struct with a `bytes` field, and the title and description columns
(`--title`, `--description`, default `title` and `description`) become
`pan:title` and `pan:description` when the file has them. A row with no
picture is named and passed over.

Each picture is sent with `POST /pan/{org}/{store}/media?if_new=true`. A
store that already holds the same picture, the same `pan:imageSha256Hash`,
stores nothing and answers `200` with the one it holds and
`"already": true`; a new one is stored and answered `201` as usual. So an
import can be stopped and run again, and a picture never lands twice.

`--set <id>` puts every picture, new or already there, in that set, made
when missing. `--limit N` stops after N new pictures. `--shuffle` takes
them in random order: a folder's files, or Parquet's files, row groups and
the rows in each, so no more than one row group is held in memory.

### Copying a set into another store

`POST /pan/{org}/{store}/imagesets/{id}/export` with
`{"to": "org/other", "limit": 100, "dry_run": false}`, or
`pan export <org/store> <pan/ImageSet/id> <org/other>`, copies the set's
images into another store on the same `pand`. Each image comes whole: the
picture and the file it arrived as, the thumbnail, every enrichment record
with its answer, maps and vector files, every statement about it and its
records, and its vector in each index, face vectors included. Nothing is
computed again in the other store; a stage that had run for the image has
run there too. The caller must be allowed to read the store copied from and
to write the other.

The image keeps its id. Its own addresses, and those of its thumbnail,
references and records, take the other store's root, in the graph and in
each copied `.nq` record, and so does a link to another image of the set. A
link to anything else in the store copied from (an image outside the set,
another set) is left out: the copy does not point back. The other store gets
a set of the same id, title and description when it has none.

An image the other store already holds in the set is passed over, so the
copy goes in batches (`limit`, default 100, at most 2,000) until `remaining`
is 0, and can be run again at any time. `pan export` does the batches
itself. An image whose id the other store uses for something else, or whose
file's place there is taken, is skipped and named in `skipped`, and is tried
again on the next call. `dry_run` counts one batch and writes nothing.

## Deleting, and the trash

Deleting an image or a video moves it to its store's trash. From outside it
is gone at once: `GET /pan/media/{id}` answers 404, and no search, query or
set finds it. On disk it waits in `<store>/_ignore/trash/<id>/` and can be
brought back.

| to | command | route |
|---|---|---|
| see what a delete would move, changing nothing | `pan delete-plan '<pan/Image/id>' …` | `GET /pan/media/{id}/delete-plan` |
| delete | `pan delete '<pan/Image/id>' …` | `DELETE /pan/media/{id}` |
| see what is in the trash | `pan trash list [<org/store>]` | `GET /pan/{org}/{store}/trash` |
| bring one back | `pan trash restore '<pan/Image/id>' …` | `POST /pan/trash/{id}/restore` |
| remove a store's trash from disk now | `pand purge <org/store>`, with pand stopped | none |

**What a delete takes.** Everything that exists only because of that one
media object: the file, the file as it arrived when Pan converted it to PNG,
the thumbnail, every file a stage wrote, every statement in the graph about
it and its records, its set memberships, and its entries in the vector
indexes. When `pand` knows who is calling, the trash notes who asked.

**What it does not touch.** Anything else that points at the deleted object:
another image's `pan:relatedToId` to it, or a reference held outside Pan.
Those keep pointing at something that now answers 404.

**When it is really gone.** After `trash_keep_days` (30 when absent) `pand`
removes it from disk, at start and once a day. `pand purge <org/store>`,
run while pand is stopped, removes the whole trash at once (see
[Purging a store](#purging-a-store-pand-purge)). Either way every file goes.

**Restoring** is a recovery, like restoring from a backup. The object's own
files, statements and vector index entries come back as they were. Nothing
is repaired around it: if a set it belonged to was deleted meanwhile, the
answer names that set under `missing_sets` and the link leads nowhere.
Restore is refused, with nothing changed, if the id or a file's place is in
use again.

A trash folder holds `trashed.json` (what it was, when, who), `statements.nq`
(its statements), `files/` (each file at the path it had) and `vectors/`
(its vectors). The trash is not in the graph.

## The HTTP API

Every route begins `/pan`. `http://127.0.0.1:7403/pan/swagger-ui` is the
interactive reference, and `/pan/api-docs/openapi.json` the OpenAPI
document. A route with `{org}/{store}` names one store. A route with
`/media/{id}` takes a bare id, the bracket form or the full IRI, and `pand`
finds the store. An id can be in more than one store, since a copied set
keeps its ids; then `?store=org/name` says which, and a full IRI picks the
store whose addresses it carries. Without either, such an id is answered
`400 ambiguous`, naming the stores.

| Route | What it does |
|---|---|
| `GET /pan/health` | Whether `pand` is up and what it has been doing |
| `GET /pan/whoami` | Which identity provider is configured and who the caller is |
| `GET /pan/stores` | The stores, with each store's vector indexes |
| `POST /pan/media`, `POST /pan/{org}/{store}/media` | Store a file: raw bytes, `Content-Type` naming the media type |
| `GET /pan/media/{id}` | The file |
| `GET /pan/media/{id}/thumbnail` | Its thumbnail |
| `GET /pan/media/{id}/facts` | Every fact about it (`pan info`) |
| `GET /pan/media/{id}/state` | Its stages (`pan state`) |
| `POST /pan/media/{id}/set`, `/unset`, `/redo`, `/xmp` | Described above |
| `GET /pan/media/{id}/embedding` | Its stored vector |
| `DELETE /pan/media/{id}`, `GET /pan/media/{id}/delete-plan` | Delete, or preview a delete |
| `POST /pan/trash/{id}/restore`, `GET`/`DELETE /pan/{org}/{store}/trash` | The trash |
| `POST /pan/query` | SPARQL against a named or default store |
| `GET`/`POST /pan/{org}/{store}/sparql` | SPARQL 1.1 Protocol for one store |
| `POST /pan/search` | Vector search with an optional graph filter |
| `GET /pan/faces/{id}/similar` | The faces nearest to one face |
| `/pan/imagesets…`, `/pan/videosets…`, `/pan/{org}/{store}/imagesets…`, `/pan/{org}/{store}/videosets` | Sets |
| `GET /pan/{org}/{store}/embeddings` | Every vector in one index |
| `POST /pan/{org}/{store}/vectors` | The vectors of the ids asked for |
| `POST /pan/{org}/{store}/score` | Score every image with weights the caller sends |
| `GET /pan/{org}/{store}/images` | The images changed since an instant |
| `POST /pan/{org}/{store}/indexes/{name}/rebuild` | Rebuild one vector index |
| `POST /pan/{org}/{store}/rename-namespace`, `/retype-dates` | Maintenance |

### Health: `GET /pan/health`

Answered from memory; it runs no query.

```json
{
  "ok": true,
  "version": "0.1.1",
  "uptime_secs": 5400,
  "pid": 12345,
  "startedAt": "2026-01-01T08:00:00Z",
  "stores": ["default/default"],
  "default": "default/default",
  "stages": { "caption": "qwen3-8-27b", "segment": "sam3 (off)" },
  "images_stored": 12,
  "model_calls": 40,
  "counts": [
    { "store": "default/default", "images": 100, "thumbnails": 100, "captions": 90,
      "embeddings": 80, "poses": 100, "regions": 70, "depths": 100, "faces": 100 }
  ],
  "last2h": {
    "bucketStartEpoch": 1767250800,
    "bucketSeconds": 300,
    "processed": 38,
    "failed": 2,
    "meanMs": 4100.5,
    "p95Ms": 9000,
    "maxMs": 12000,
    "processedBuckets": [0, 0, 3, "… 24 numbers"],
    "failedBuckets": [0, 0, 0, "… 24 numbers"],
    "byKind": { "caption": { "…": "the same fields for one stage" } }
  },
  "lastCompletedAt": "2026-01-01T09:29:40Z",
  "upstreamLastAnswer": { "at": "2026-01-01T09:29:58Z", "ok": true, "detail": "caption: 200" }
}
```

- `stages` maps each configured stage to its model name, with ` (off)`
  after a disabled one.
- `images_stored` and `model_calls` count since this process started.
- `counts` is per store: its images and how many have each kind of record.
  It is recounted in the background about once a minute. A store not counted
  yet since the start is absent here and present in `stores`.
- `last2h` covers the model calls of the last two hours in 24 five-minute
  buckets, oldest first. `processed` counts calls whose result was stored and
  `failed` the others; a `busy` answer is counted in neither. `meanMs`,
  `p95Ms` and `maxMs` are call times in milliseconds; `p95Ms` is approximate.
  `bucketStartEpoch` is the start of the first bucket, in seconds since the
  epoch. `byKind` holds the same fields per stage. It is kept in memory, so a
  restart begins it again at zero.
- `lastCompletedAt` is when a model call's result was last stored. Absent
  until one is.
- `upstreamLastAnswer` is the last answer from any model address: when,
  whether it was a success, and the stage and status. Absent until a call is
  made.

### SPARQL

`POST /pan/query` takes `{"store": "org/name", "query": "…"}`; `store` is
optional and defaults to the default store. `pan sparql` uses it.

`/pan/{org}/{store}/sparql` follows the SPARQL 1.1 Protocol: `GET` with
`?query=`, `POST` with `Content-Type: application/sparql-query` and the
query as the body, or `POST` with a form body carrying `query=`.

Both answer `application/sparql-results+json` for SELECT and ASK, and
N-Triples for CONSTRUCT and DESCRIBE. A query on the per-store route stops
when its caller closes the connection.

**Dates are `xsd:dateTime`.** The date properties (`createdDate`,
`updatedDate`, `mediaCreatedDate`, `renderRequestDate`, `producedDate`,
`enrichmentCompleteDate`) are typed in the graph. XMP carries a date as
plain text; `pand` puts the type on as it reads. A query that compares one
of these against a plain string literal matches nothing: compare against
`"..."^^xsd:dateTime`.

### Searching: `POST /pan/search`

Ranks images by how close their embedding is to a query. The query takes
one of three forms:

- `vector`: floats in the index's own space.
- `like`: a stored image, `<pan/Image/x>` or its bare id, whose own vector
  is the query. It is left out of its own hits.
- `text`: `pand` sends the words, and no image, to the configured embed
  endpoint and searches with the vector that comes back.

Other fields:

- `where`: optional SPARQL patterns constraining `?s`, the image, with
  `pan:`, `copia:` and `git-lex:` declared. It runs first and the ranking
  happens among the images it admits. For example
  `"where": "?s pan:relatedToId <https://subtexture.org/acme/photos/pan/ImageSet/x> ."`
  searches inside one set of the store `acme/photos`. The set's IRI is
  under its store's root, the same root as the store's images; a store
  with no owner in `.lex/repo.yml` uses `https://subtexture.org/`.
  Without `where` there is no graph pass.
- `k`: how many hits, default 10.
- `index`: the vector index to search, named by its model. Default: the
  `embed` model while that stage is on, else the `embed-8b` model. With
  the 8B as the default, `kind: any` is refused: the video index is in the
  2B's space, so search `kind: image` and `kind: video` separately.
- `store`: the store to search. Default: the store holding `like`, else the
  default store.

The answer is `{"hits": [{"id": "<pan/Image/x>", "score": 0.93}], "index":
"qwen3-vl-embedding-8b"}`, the score being cosine similarity and `index` the
index searched (with `kind: any`, the image index). Only images that already have a vector can be
hits. A search by text fails with 503 while the embed endpoint is down,
since the vector has to come from the same model as the index. A search by
text in another index uses the model that built that index; an index whose
model takes no text is searched by `vector` or `like`.

#### Looking again: `rerank` and `prefer`

Two optional blocks take the nearest hits and order them again.

- `rerank`: `{"candidates": 24, "instruction": "...", "image_tokens": 256}`.
  The nearest `candidates` hits (default 24, at most 100) are sent with the
  text query to the reranker named by `rerank:` in `config.yml`, which
  reads the query against each image and gives each a relevance score from
  0 to 1. Text queries only. Each image costs the reranker roughly a
  second; `image_tokens` (64 to 1280, server default 512) sets how finely
  it looks, and 256 is about twice as fast.
- `prefer`: `{"judge": "org/store", "axes": ["aesthetic"], "weight": 0.3}`.
  For each candidate `pand` reads the Punctum judge's percentile on each
  axis (default axis `punctum`) and takes their mean as the preference. The
  final score is `(1 - weight) * relevance + weight * preference`. The read
  is made with the caller's own token, so a judge the caller may not read
  is refused. Without `rerank`, relevance is the hit's place among the
  candidates (1 for the nearest, 0 for the last), and `candidates` (default
  50, at most 1000) sets how many are weighed.

With either block, each hit also carries `relevance`, and with `prefer`,
`preference`, `axes` (the percentile on each axis) and `unscored: true`
when the judge has scored the image on none of the axes; such an image
counts as 0.5. `score` is then the final score, and the best `k` are
returned.

### Vectors

`GET /pan/media/{id}/embedding` returns one image's stored vector as a
`.npy` file (float32, shape `(dim,)`). `?index=` names another index when a
store has more than one.

`GET /pan/{org}/{store}/embeddings` returns every vector in one index.

- By default the body is `application/x-ndjson`, one line per image:
  `{"id": "<pan/Image/x>", "vector": [floats]}`.
- `?format=f32` or `?format=f16` sends binary: a stream of records, each one
  byte of id length, the bare id in UTF-8, then `dim` little-endian floats.
  The half floats are converted from the stored values, so `f32` is exact.
- `?index=` picks the index.
- `?since=<RFC3339 with a zone>` returns only the vectors written at or
  after that instant: new images, and images embedded again.
- Headers: `X-Pan-Dim` (vector length), `X-Pan-Count` (records that
  follow), `X-Pan-Dtype`, and `X-Pan-Snapshot`, the server's instant the
  copy was taken.
- `Accept-Encoding: gzip` or `zstd` compresses the answer. The text form
  shrinks well; the binary forms barely do.

A client takes the whole index once, keeps `X-Pan-Snapshot`, and sends it
back as its next `?since=`. Using the server's instant, not its own clock,
means two machines whose clocks disagree neither drop rows nor repeat them.

`POST /pan/{org}/{store}/vectors` returns the vectors of chosen images:

```json
{"ids": ["<pan/Image/abcd2345>", "efgh6789"], "index": "qwen3-vl-embedding-2b", "format": "f16"}
```

`ids` holds at most 10,000 ids, bracket form or bare. `index` defaults to
the search default above and `format` to `f16`. The records come back in
the order asked, in the same formats as `/embeddings`. An id with no vector
is left out: `X-Pan-Count` says how many records follow and `X-Pan-Missing`
how many ids were left out.

### Scoring: `POST /pan/{org}/{store}/score`

Scores every image in a store with a linear model the caller sends, and
returns the images worth looking at. Nothing is stored. It is meant for a
client that has trained a small classifier on Pan's vectors and wants it
applied to the whole store without downloading every vector.

A *head* is one weight row per index plus a bias. For each image, head `h`
is `sigmoid(sum over indexes of weights · vector + bias[h])`. Each image
gets the mean and the standard deviation of its heads, and a percentile:
the rank of its mean among the images scored, 0 to 1.

```json
{
  "indexes": [
    { "index": "qwen3-vl-embedding-2b", "heads": [[0.01, -0.02, "… dim floats"], ["… a second head"]] },
    { "index": "buffalo-l-primary-v1", "heads": [["…"], ["…"]], "optional": true, "present_bias": [0.1, 0.1] }
  ],
  "bias": [0.0, 0.0],
  "exclude_rejected": true,
  "exclude_ids": [],
  "where": { "set_id": "<pan/ImageSet/portraits>" },
  "slices": { "top": 64, "gray_zone": 128, "random": 64 },
  "include_all_scores": false
}
```

- `indexes`: one entry per vector index, each with one weight row per head,
  as long as the index's vectors. Every index has the same number of heads.
  With `optional: true`, an image that has no vector in that index is still
  scored and the index adds nothing for it; `present_bias` is then added per
  head only when the image does have a vector there. Without `optional`, an
  image missing the vector is not scored.
- `bias`: one number per head.
- `exclude_rejected`: leave out images with `pan:isRejected` true. Default
  true.
- `exclude_ids`: further images to leave out.
- `where.set_id`: score only the members of one ImageSet.
- `slices`: how many images to return in each group. `top` is the highest
  means, `gray_zone` the means nearest 0.5, and `random` a uniform draw from
  the rest. No image is in two groups. Defaults: 64, 128, 64.
- `include_all_scores`: also return every scored image.

The answer holds `scored`, `excluded`, `missing_vectors`, `milliseconds`,
and the lists `top`, `gray_zone` and `random` (plus `all` when asked). Each
entry is an image id with its `mean`, `std` and `percentile`.

### Faces: `GET /pan/faces/{id}/similar`

The face stage writes one `pan:Face` record per face the model found,
reached from the image through `pan:faceData` and `pan:item` like every
other stage's records. Each record carries the box, the five landmarks, the
head pose, the score and the path of its identity vector. The vector sits in
an index named after the face model, under the Face record's id, because an
image can have many faces.

`GET /pan/faces/{id}/similar?k=10` takes a Face id and answers with the
nearest other faces, each with the image it is in and a cosine score. For
the InsightFace `buffalo_l` model, a score of about 0.4 or more usually
means the same person. A Face is not a person: nothing in the graph says
whose face it is.

### What changed since: `GET /pan/{org}/{store}/images`

Every record carries `pan:updatedDate`: when its own file was last written,
by any route (a rating or flag set or unset, a stage's result, a producer's
XMP add, a set's creation). It equals `pan:createdDate` at ingest.

A reader that caches a store's images asks what changed:

```
GET /pan/mysquad/alice/images?since=2026-11-06T08:00:00-08:00
```

The answer is one JSON object: `snapshot`, `pand`'s instant to send back as
the next `since`, and `images`, the images whose file was written at or
after `since`, oldest first, each as `id`, `updated_date`, `rating` (0 when
unrated), `is_picked` and `is_rejected` (false when absent). A cleared mark
is a row like any other, so a reader learns a pick was removed. Without
`since`, every image carrying the date. The snapshot is taken before the
read, so a change landing during the call comes again next time and is never
missed; a reader keeps the newest state it has seen per image. The answer is
compressed with `gzip` or `zstd` when `Accept-Encoding` asks.

Adding an image to a set rewrites the image's file, so membership changes
appear here as rows for the image. Deleting a set rewrites each member's
file, so it appears as one row per member. A set's own `updated_date` is on
`GET /pan/imagesets`.

## Who is calling

Pan does not need to know who is calling it, and by default it does not
ask. With no `identity:` block in `config.yml`, `pand` reads no identity
from any request.

To have `pand` learn who each caller is, name an identity provider:

```yaml
identity:
  provider: subtexture
  # keys: ~/.config/subtexture/identity/jwks.json   # the default
```

`subtexture` is the one provider built. Any other name stops `pand` at
start. `keys` is a JWKS file (RFC 7517) holding the public keys of the
agents on this machine. A caller sends its token in the standard header,
`Authorization: Bearer <token>`; `pand` checks the signature against that
list and then knows which agent is calling.

| the request carries | pand |
|---|---|
| no `Authorization` header | answers as always; the caller is unknown |
| a token that checks out | answers as always; the caller is known |
| a token that fails its check | `401`, `WWW-Authenticate: Bearer error="invalid_token"`, and the reason |
| a token, but no key list on this machine to check it with | answers as always; the caller is unknown |

`GET /pan/whoami` says which provider is configured (`off` when none) and
who `pand` takes the caller to be.

A service that sends requests for someone, such as a UI, does not hold that
person's key. It has a key of its own and a **grant** the person signed, and
it sends a service's token. `pand` checks the grant against the person's
listed key, checks that the grant is still in `grants.json` beside the key
list (read at every request, so a grant that is ended stops working at
once), and checks the token against the key the grant names. `/whoami` then
gives both:

```json
{ "identity": "subtexture",
  "caller": "https://subtexture.org/soul/Soul/<identity id>",
  "actor": "example-ui" }
```

`caller` is who the request is for. `actor` is the service acting for them,
and is absent when someone calls with their own token. A delete records both
in the trash note (`trashed_by`, `trashed_through`).

## Who may do what

`pand` runs in one of two modes. The mode is `auth_mode` in
`~/.config/subtexture/config.toml`, shared by every Subtexture daemon, or the
`SUBTEXTURE_AUTH_MODE` environment variable. With neither, the mode is
`permissive`: Pan installed alone is open on its own machine. `pand` reads
the setting again every few seconds, so a change needs no restart.
`GET /pan/health` reports the mode in force as `authMode`.

| | `permissive` (the default) | `enforced` |
|---|---|---|
| a caller with no token | reads and writes any store | `401` on every store route |
| a token that fails its check | `401` | `401` |
| reading a store | anyone | the store's owner, the machine's owner, and whoever the store is shared with |
| writing to a soul's store with a token | the store's owner or the machine's owner; anyone else `403` | the same |
| writing to a store outside any soul's repo | anyone | the machine's owner |
| a service's token | must carry `pan:read` to read, `pan:write` to write | the same |

`/pan/health`, `/pan/whoami` and `/pan/stores` are always answered.

A store's **owner** is the soul whose repo the store is in. The **machine's
owner** is the identity in `owner.json` in the identity folder. A store is
**shared** when its repo's `.lex/repo.yml` says `visibility: shared`, and it
is then read by the souls and squads its graph's description names with
`pan:readableBy`. `visibility: public` lets anyone read, token or not.
`visibility: private`, the default, is the owner alone.

`.lex/repo.yml` may also name further owners, each a soul's address in the
same form `readable_by` takes:

```yaml
owners:
  - https://subtexture.org/acme/alice/soul/Soul/alice
  - https://subtexture.org/acme/bob/soul/Soul/bob
```

`pand` lets each read and write the store as its own soul does, in either
mode; a service acting for one still needs the scope. Other daemons do not
read `owners:`, so a store whose owners should also read it through them
says `visibility: shared` and lists the same souls in `readable_by`.

A route that names a media id or a set id with no store, such as
`GET /pan/media/{id}`, is checked against the store that holds the id.
`GET /pan/faces/{id}/similar` with no store named looks only in the stores
the caller may read.

### What `/pan/stores` says about each store

```json
{ "org": "mysquad", "store": "alice",
  "base": "https://subtexture.org/mysquad/alice/",
  "folder": "/home/me/agents/mysquad/alice",
  "as_of": {},
  "root": "/home/me/agents/mysquad/alice/.pan",
  "is_default": true,
  "indexes": { "qwen3-vl-embedding-2b": { "dim": 2048, "count": 1200 } },
  "graphs": [ { "graph": "https://subtexture.org/mysquad/alice/pan/NamedGraph/pan",
                "kind": "media",
                "owner": "https://subtexture.org/mysquad/alice/soul/Soul/alice",
                "visibility": "private" } ] }
```

`base` is what every data address in the store starts with. `folder` is the
soul's repo, or a bare store's own folder. `root` is the older name for where
the store's own files are; it will be removed, so read `folder`. Both are
left out for a caller who may not read the store. `graphs` lists the store's
one named graph with its owner, its visibility and, when shared, `readableBy`:
a router reads the access rules from here and needs no query to learn them.

## Maintenance

### Rebuilding a vector index

Each vector index is two files under `<store>/_ignore/hnsw/<name>/`:
`index.usearch` and `keymap.json`. A save writes each one beside its target
as a `.partial` file and renames it into place, so stopping `pand` at any
moment leaves the pair on disk whole.

`pand` saves a changed index every thirty seconds and when it stops, not
after every write. `pand stop` and `pand restart` save on the way out. A
kill that does not (`kill -9`, a power cut) can lose the last thirty seconds
of vectors from the index. They are still on disk as `.npy` files, and a
rebuild puts them back:

```
POST /pan/mysquad/alice/indexes/buffalo-l/rebuild
```

That reads every record in the graph whose `pan:enrichmentModel` is the
index name and that carries a `pan:vectorPath`, loads each `.npy`, builds
the index again and saves it over the old one. Nothing is written to any
index while it runs. The answer says how many vectors went in and names, up
to twenty, any record whose `.npy` is no longer on disk; those stay out
until the stage runs again for their image. An index name the graph knows
nothing about is refused. Use the same route when an index file is damaged:
a damaged index fails its first write with the file's path.

### Moving facts from one namespace to another

A producer's facts are loaded as written, so a producer that changes the
spelling of its namespace leaves a store with the same field under two IRIs.
`POST /pan/{org}/{store}/rename-namespace` with `{"from": "…", "to": "…"}`
moves every fact in that store whose predicate (or IRI value) sits under
`from` to the same name under `to`, in the graph and in each image's XMP,
one image at a time. The answer says how many images were rewritten and how
many facts moved. Running it again does nothing. An image whose file cannot
be rewritten has its facts put back and the call stops there, so no image
disagrees with its own file.

### Retyping dates

`POST /pan/{org}/{store}/retype-dates` turns any date a store holds as plain
text into `xsd:dateTime`. It changes the graph only, reports per property
how many values it retyped, and names any value that is not an RFC3339 date
with a zone without touching it. A second call changes nothing.

### Renaming a property: `pand rename-property`

```sh
pand stop
pand rename-property mysquad/alice oldName newName
```

Gives one of Pan's own properties a new name in everything one store holds:
the graph, the record files, and the XMP inside each image and video.
`<from>` and `<to>` are the names without `pan:`. `pand` must be stopped
first; the command refuses to run beside one. Only the name changes. Stopped
part way, the store does not open until the same command has been run again
to the end.

### Moving addresses: `pand move-addresses`

```sh
pand stop
pand move-addresses mysquad/alice
```

Rewrites every address in one store so it begins with the squad and user
that the soul's `.lex/repo.yml` names, for example
`https://subtexture.org/mysquad/alice/pan/Image/k7m2p9x4`. `pand` must be
stopped first. The command builds a new graph beside the old one, checks
that the two hold the same number of statements, rewrites the store's record
files, and only then puts the new graph in place. No image or video file is
touched. Once the new graph is in place, the old one is removed. A store whose addresses are already right is left
alone. If the command is interrupted, `pand` will not open that store until
the same command is run again.

Use it once per store, when `pand`'s start-up log says that a store's
addresses do not begin where its `.lex/repo.yml` says they should.

### Purging a store: `pand purge`

```
pand purge <org/store> [--rejected] [--dry-run]
```

Removes for good what a store no longer holds, so that no trace of it is
left anywhere in the store's folder. Use it before a store's folder is
published. `pand` must be stopped first.

Every purge:

- removes the whole trash folder, whatever is in it;
- removes anything else in `_ignore/` that Pan does not use, such as a copy
  of the graph left by an older move of addresses;
- writes every search index again from scratch, holding only the vectors
  kept, with an empty journal (removing a vector only marks it dead in the
  old file);
- copies the graph into a new graph store that replaces the old one, which
  is removed (the graph's database keeps removed statements in its files
  until it compacts them).

With `--rejected` it first removes every image and video marked
`pan:isRejected true`: every file the graph names for it, any other file in
the store named with its id, its statements and any statement pointing at
it, and its vectors. Other media that pointed at it have their XMP written
again.

Last, it reads every statement in the new graph and every file left in the
store for the ids, addresses and image hashes of everything removed, and
compares any file the size of a removed one by its sha256. If anything is
found it fails loudly and lists where.

With `--dry-run` it only says what would be removed. Without, it says the
same and asks you to type `purge`; it runs only at a terminal. There is no
undo. Nothing outside the store's folder is touched: `pand`'s log, other
stores holding copies of the same pictures, and the disk's free space and
snapshots. Neither are copies that other tools keep. A conversation
transcript that showed a picture holds it, and so does a producer's record of
what it sent. "No trace" means no trace in the store's folder.

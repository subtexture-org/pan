# Pan

Pan is a media store that runs on your own machine. It keeps images and
videos on disk, writes what it knows about each file into the file's own XMP
metadata, and describes every file in a graph database that you can query
with SPARQL. It can also call model servers to add captions, embeddings,
poses, outlines, depth maps and faces, and it searches by vector similarity
and by graph pattern in one request.

Pan is two programs built from one crate:

- **`pand`** is the daemon. One runs per machine. It is the only program that
  reads and writes a store, and it serves an HTTP API on port 7403.
- **`pan`** is the command line. It talks to `pand` over HTTP and never
  touches a store's files.

Pan works on its own. It is also the media layer of the Subtexture stack,
where one `pand` serves a store for each agent.

## What you need

- A Unix-like system. `pand stop` and `pand restart` use `pgrep` and `kill`.
- A Rust toolchain with `cargo`.
- `ffmpeg` on the `PATH`, only if you store video. Pan uses it to take the
  first frame as the thumbnail. Without it a video is still stored, with no
  thumbnail.
- Optional: one or more model servers. See [Model servers](#model-servers).

## Install

```sh
git clone https://github.com/subtexture-org/pan.git
cd pan
cargo install --path . --locked     # installs pand and pan
```

## Configure

`pand` reads one file: `~/.config/pan/config.toml`, or the older
`~/.config/pan/config.yml`. Both carry the same keys. With no file it serves
one store at `~/.pan` and calls no models, which is enough to store, tag and
query media. On a machine with the Subtexture stack the file is
`~/.config/subtexture/pan/config.toml`; `pand help` names the file in use.

To start from the example:

```sh
mkdir -p ~/.config/pan
cp config.example.yml ~/.config/pan/config.yml
pand check-config
```

`pand check-config` reads the file and says whether `pand` would accept it:
how many stores, which port, and which model stages are on. It changes
nothing. `pand` refuses to start on a key it does not know, so a mistyped
line is an error and never a setting that is silently ignored.

The example file turns on every model stage and points them at
`http://127.0.0.1:7406`. If you have no model server, delete the `models:`
block or set `enabled: false` on each stage.

A short configuration:

```yaml
stores:
  - ~/.pan                    # a folder; it is created on first start
default: ~/.pan               # where `pan put <file>` lands when no store is named
port: 7403
models:                       # optional; leave out to call no models
  embed:
    url: http://127.0.0.1:7406/percept/embed
    model: qwen3-vl-embedding-2b
  pose:
    url: http://127.0.0.1:7406/percept/pose
    model: rtmw-x-l
    enabled: false            # declared, but not called
```

A store listed here is a plain folder. Do not list a git repository unless
it is a git-lex soul repository: `pand` treats any folder containing `.git`
as one and expects a `.lex/repo.yml` inside it.

Every key is described in
[docs/overview-and-configuration.md](docs/overview-and-configuration.md).

## Start the daemon

```sh
pand            # start in this terminal; refuses if a pand is already running
pand status     # is it running, and how far has each stage got
pand stop       # stop it
pand help       # every pand command

pand daemon start     # or: start in the background, return once it answers
pand daemon restart   # stop every pand, start one in the background
pand daemon status --json
```

`pand` runs in the foreground and stops with ctrl-c. Its log is printed in
the terminal and appended to `~/.pan/logs/pand.log`.

`pand start` and `pand restart` are the same command: they stop **every**
`pand` process on the machine, then start a new one in this terminal. Each
running `pand` gets five seconds to finish what it is writing. Use `pand`
alone when you only want to start one.

## Quick start

```sh
# Put an image in the default store. The answer is its id.
pan put ~/Pictures/sample.png
# <pan/Image/k7m2p9x4>

# What pand knows about it, and which stages have run
pan info  '<pan/Image/k7m2p9x4>'
pan state '<pan/Image/k7m2p9x4>'

# Rate it. The rating is written to the graph and into the file's XMP.
pan set '<pan/Image/k7m2p9x4>' rating=4 isPicked=true

# Make a set and put the image in it
pan imageset create portraits "Portraits worth keeping"
pan imageset add  '<pan/ImageSet/portraits>' '<pan/Image/k7m2p9x4>'
pan imageset show '<pan/ImageSet/portraits>'

# Query the graph with SPARQL; the pan: prefix is declared for you
pan sparql 'SELECT ?s ?r WHERE { ?s pan:rating ?r . FILTER(?r >= 4) }'

# Fetch the file or its thumbnail
pan get '<pan/Image/k7m2p9x4>' out.png
pan get --thumbnail '<pan/Image/k7m2p9x4>' thumb.jpg

# The same over HTTP; a machine that enforces auth wants your soul's token
curl -H "Authorization: Bearer $(git lex identity token)" \
     -o out.png http://127.0.0.1:7403/pan/media/k7m2p9x4

# Interactive API documentation
open http://127.0.0.1:7403/pan/swagger-ui
```

An id such as `<pan/Image/k7m2p9x4>` is the short form of the image's IRI.
Quote it in the shell, because `<` and `>` are shell characters.

## The `pan` commands

Run `pan` alone for the full help. `<org/store>` names a store the way
`pan store list` lists it; leave it out to use the default store.

| Command | What it does |
|---|---|
| `pan put [<org/store>] <file> [key=value …]` | Store an image or a video, and optionally set fields on it |
| `pan info <id>` | Every fact the graph holds about one image or video |
| `pan state <id>` | Which stages have run for it and which are pending |
| `pan set <id> key=value …` | Set fields: `rating=4`, `isPicked=true`, `title="…"`, `relatedToId='<pan/ImageSet/x>'` |
| `pan unset <id> key …` | Remove fields |
| `pan redo <id> <stage>` | Forget one stage's result for one image so the stage runs again |
| `pan sparql [<org/store>] "<sparql>"` | Run SPARQL against one store's graph |
| `pan query ['<id>' [name=value …]]` | Run a stored query by its id |
| `pan store list` | List the stores `pand` serves |
| `pan store add [<path>]` | Set a store up and have `pand` serve it |
| `pan store remove <org/store>` | Stop serving a store; its folder stays |
| `pan imageset create\|set\|list\|show\|add\|remove\|delete` | Work with sets of images |
| `pan videoset create\|set\|list\|show\|add\|remove\|delete` | The same for sets of videos |
| `pan delete-plan <id> …` | Show what a delete would move to the trash; changes nothing |
| `pan delete <id> …` | Delete images or videos; they move to the trash |
| `pan trash list [<org/store>]` | What is in the trash |
| `pan trash restore <id> …` | Bring deleted media back |
| `pan trash empty <org/store>` | Remove a store's trash from disk now |

`pan query` runs stored queries, which are documents kept by git-lex. It
works only inside a git-lex soul repository with `gitlexd` running. On a
standalone install, use `pan sparql`.

Deleted media leaves the graph, search and sets at once, and waits in the
store's trash for 30 days (`trash_keep_days` in `config.yml`). After that
`pand` removes it from disk.

## Model servers

Pan ships no models. A *stage* is one kind of model output: a caption, an
embedding, and so on. Each stage in `config.yml` has a `url`, and `pand`
posts images to it.

- The **caption** stage sends an OpenAI chat-completions request. Any server
  or provider that speaks that format works.
- The **embed**, **dino**, **pose**, **segment**, **depth** and **face**
  stages send an image as a multipart upload and read JSON back. The request
  and answer for each are specified in
  [docs/perception-contract.md](docs/perception-contract.md).
  Any server that implements that document works. The example configuration
  assumes one such server at `http://127.0.0.1:7406`; Iris, a companion
  model router, is one implementation.

Pan stores and serves media without any model server. With no `models:`
block no stage runs. When a stage is configured and its server cannot be
reached, the stage waits and tries again every few seconds; images stay
pending and nothing is lost. `pan state <id>` shows each stage as `done`,
`pending`, `holding` (a call failed and is waiting to be retried) or `off`.

## What Pan does with a file

1. **Reads its metadata.** XMP already in an arriving PNG is parsed and
   loaded into the graph as written.
2. **Stores it.** An image is always stored as PNG. A JPEG, WebP, GIF or
   TIFF is converted once, and the file as it arrived is kept beside it. A
   video (MP4 or MOV) is stored as delivered.
3. **Writes its own metadata.** Pan adds its block to the file's XMP: the
   id, dates, path, size, and later the captions and one reference per
   model run.
4. **Makes a thumbnail.** A JPEG with a long edge of at most 512 pixels.
5. **Commits to the graph.** Every statement about the file goes into an
   embedded Oxigraph database.
6. **Runs the stages.** For each configured stage, `pand` asks the graph
   which images have no result from that stage's model, calls the model, and
   saves each result as an N-Quads record (`.nq`) with its vector (`.npy`),
   map or overlay (`.png`) beside it. Videos do not go through the stages.

## Searching

- **By graph pattern:** `pan sparql`, or `GET`/`POST
  /pan/{org}/{store}/sparql`.
- **By similarity:** `POST /pan/search` ranks images by embedding distance
  to a vector, to a stored image, or to a text. An optional SPARQL `where`
  restricts the search to the images it matches, so one request can ask for
  "images rated 4 or more that look like this one".
- **By face:** `GET /pan/faces/{id}/similar` returns the faces nearest to
  one face record. Pan records faces and how similar they are. It does not
  group them or say whose face it is.

## Store layout

A store is one folder. Everything inside `_ignore/` is runtime data.

```
<store>/                                  e.g. ~/.pan
├── pan.yml                               optional: the store's org and name
└── _ignore/
    ├── oxigraph/                         the graph database
    ├── hnsw/<model>/                     one vector index per model
    ├── ImageSet/<id>.nq                  one file per set of images
    ├── VideoSet/<id>.nq                  one file per set of videos
    ├── trash/<id>/                       deleted media, until it is removed
    └── media/                            the media root
        ├── image/
        │   ├── img/
        │   │   ├── original/YYYY/MM/DD/<stem>.jpg      the arrival, when it was not PNG
        │   │   ├── source/YYYY/MM/DD/<stem>.png        the image: always PNG, XMP inside
        │   │   └── jpg/YYYY/MM/DD/<stem>_512.jpg       the thumbnail
        │   └── enrichment/                             model output
        │       ├── caption/YYYY/MM/DD/<stem>.caption.<model>.nq
        │       ├── segment/YYYY/MM/DD/<stem>.segment.<model>.nq
        │       ├── pose/YYYY/MM/DD/<stem>.pose.<model>.nq
        │       ├── depth/YYYY/MM/DD/<stem>.depth.<model>.nq
        │       ├── face/YYYY/MM/DD/<stem>.face.<model>.nq
        │       └── embed/YYYY/MM/DD/<stem>.embed.<model>.nq
        └── video/
            └── img/
                ├── source/YYYY/MM/DD/<stem>.mp4        the video as delivered
                └── jpg/YYYY/MM/DD/<stem>_512.jpg       its first frame
```

`<stem>` is `YYYYMMDD-HHMMSS-<id>`: the local date and time the file was
stored, and its id.

When `media_volume` is set in `config.yml`, the media root moves to
`<media_volume>/<org>/<store>/pan/` and the rest of the store stays where it
is. This keeps large files off the system drive.

The full layout and naming rules are in
[docs/file-layout.md](docs/file-layout.md).

## Documentation

- [Overview and configuration](docs/overview-and-configuration.md):
  every config key, every command, and the HTTP API.
- [File layout](docs/file-layout.md): where every file goes.
- [Perception contract](docs/perception-contract.md): what a
  model server must accept and return.

## License

Apache-2.0. See [LICENSE](LICENSE).

# The perception contract: what Pan sends and expects for embed, dino, pose, segment, depth and face

This document is for people who run or write a model server for Pan.

A *stage* is one kind of model output. Each stage that calls a model has a
block under `models:` in `~/.config/pan/config.yml` with the `url` its
requests go to. `pand` makes seven kinds of request:

- **caption** follows an existing standard. Pan sends an OpenAI
  chat-completions request and reads an OpenAI chat-completions answer, so
  any server or provider that speaks it works. It is summarised at the end
  of this document.
- **embed**, **dino**, **pose**, **segment**, **depth** and **face** have no
  such standard. This document is Pan's own contract for those six. Any
  server that implements it works with Pan, and Pan expects nothing beyond
  it.

Two of the six are also called in a second form: `embed` with text and no
image (for a search by text), and `face` with `affect=true` (for the
`face-affect` stage). Both are described under their stage.

The code that sends these requests is `src/daemon/client.rs`.

## Common to all six

**The request**

- `POST` to the stage's configured `url`, body `multipart/form-data`.
- One file part named `image`: the image bytes, with a file name ending in
  `.png` or `.jpg` and a matching `Content-Type` (`image/png`,
  `image/jpeg`).
- Embed and dino get the stored PNG as it is. Pose, segment, depth and face
  get a copy of its pixels as a JPEG at quality 90 with the same width and
  height. The coordinates a server returns are therefore in the stored
  image's pixel space.
- An `Authorization: <auth>` header when the stage's config sets `auth`.
- Pan waits up to 15 minutes for an answer.

**The answer**

- `200` with a JSON object. Fields this document does not name are kept in a
  `.json` file beside the record. A missing optional field is simply absent.
- A `200` whose body is not JSON is a failure, and the image is asked for
  again later.
- `429` or `503` means "busy". The image is asked for again. A stage with
  `adaptive: true` also lowers the number of requests it keeps open, and
  waits for the number of seconds in a `Retry-After` header when there is
  one (five seconds otherwise, five minutes at most).
- `402` means the account behind the address is out of credit. The whole
  stage waits ten minutes.
- Any other `4xx` or `5xx` is a failure for that image. The image waits ten
  minutes and is asked for again. Pan never gives an image up for good.
- A server that cannot be reached at all holds the whole stage for five
  seconds.

**How many requests at once**

By default a stage keeps one request open at its address: it waits for the
answer before sending the next image. A server needs no queue to serve Pan.

With `adaptive: true` on the stage, `pand` opens more requests while doing
so makes answers come back faster, and fewer when it does not. A server that
is full should answer `429` or `503`; that is all Pan reads from it. Pan
never asks a server how much it can take.

## embed

One vector built from the image and a text together.

Request fields: `image`, and `text`, the text the vector is built from
alongside the pixels. Pan sends the image's short and long captions, one
`name: value` per line, and nothing else: the render request stays out, so a
photograph and a render are placed by the same kind of text.

Answer:

```json
{"vector": [0.01, -0.02, "… dim floats"], "dim": 2048,
 "model": "qwen3-vl-embedding-2b", "precision": "bf16", "provider": "remote"}
```

- `vector` (required): the embedding, floats. An empty or missing vector is
  a failure.
- `dim` (optional): must equal the vector's length when present.
- `model`, `precision`, `provider` (optional): `precision` and `provider`
  are recorded on the embedding.

**Text only.** For a search by text, Pan sends the same route a request with
a `text` field and no `image` part. The answer has the same shape. The
vector must be in the same space as the vectors for images, since it is
searched against their index.

## dino

One vector built from the pixels alone.

Request fields: `image` only.

Answer:

```json
{"vector": [0.03, 0.01, "… dim floats"], "dim": 1024,
 "model": "dinov3-example", "precision": "fp16", "provider": "remote"}
```

- `vector` (required) and `dim` (optional): as for embed.
- `model` (optional, checked): when present it must equal the stage's model
  label, which is the `model:` name in `config.yml` in lowercase with
  dashes. If it differs, nothing is written and the whole stage waits ten
  minutes. The vector index is named by the model, so a vector from another
  model must not land in it.
- Any other fields are kept beside the record.

## embed-8b, siglip2 and iqa

Three more stages that each write one vector per image, into the index named
by their own model.

- **embed-8b**: request and answer as for embed (the image and the captions,
  one vector), from a second embedding model. `model` is checked as for dino.
- **siglip2**: request and answer as for dino (`image` only). The same route
  sent `text` and no image answers a vector in the same space; Pan sends that
  for a search by text in this index.
- **iqa**: request as for dino. The answer carries `vector`, the model's
  features, and `score`, one number, higher for better quality. The vector
  goes in the index; the score and every other field are kept beside the
  record.

In all three, `model` may be the provider's full id: it is compared as the
label Pan files it under (the last part of the id, lowercase with dashes).

A search by text names the index, and Pan embeds the text with the model that
built that index. An index whose model takes no text (dino, iqa) is searched
by vector or by a stored image.

## pose

Request fields: `image`, and `with_keypoints` = `true`.

Answer:

```json
{"keypoints": [[[x, y, confidence], "… 133 per person"], "… one list per person"],
 "skeleton_png_b64": "<base64 PNG>"}
```

- `keypoints`: one list per detected person, each a list of
  `[x, y, confidence]` in pixel coordinates, COCO-WholeBody order (133
  points). An image with nobody in it returns an empty list. A missing
  `keypoints` field is read the same way: Pan records that the stage ran and
  found nobody.
- `skeleton_png_b64` (optional): the drawn skeleton overlay as a PNG.

## segment

Request fields:

- `image`
- `prompts`: one comma-separated string of nouns to find
- `confidence`: the score a region must reach
- `polygon_verts`: how many vertices each outline is reduced to

Answer:

```json
{"regions": [{"prompt": "person", "score": 0.93,
              "bbox": [x1, y1, x2, y2], "polygon": "x,y;x,y;..."}, "…"]}
```

- `regions`: one entry per thing found, any number per noun, none for a
  noun that found nothing.
- Per region: `prompt` (required) is the noun it answers; `score` the
  model's confidence; `bbox` four integers in pixels; `polygon` the outline
  as `x,y` pairs joined by `;`.
- The whole answer is kept beside the record.

## depth

Request fields: `image` only.

Answer:

```json
{"depth_png_b64": "<base64 PNG>", "min": 0.0031, "max": 0.98,
 "width": 1024, "height": 1536,
 "model": "depth-anything-v2-base", "precision": "fp16", "provider": "remote"}
```

- `depth_png_b64` (required): an 8-bit greyscale PNG the size of the image,
  255 nearest, 0 farthest. An answer without it is a failure and the image
  stays pending.
- `min`, `max`: the relative depth range the map was normalised from, in
  the model's own units, larger meaning nearer; not metres.
- `width`, `height`, `model`, `precision`, `provider`: optional, recorded.

## face

Request fields: `image` only.

The shape follows InsightFace's `buffalo_l` model. The numbers in this
example are illustrative, not from a real image:

```json
{"faces": [{"bbox": [300.0, 150.0, 700.0, 600.0], "score": 0.9,
            "kps": [[450.0, 330.0], [600.0, 330.0], [525.0, 420.0], [460.0, 500.0], [590.0, 500.0]],
            "pose": [-1.0, 10.0, 5.0], "age": 30, "sex": "F",
            "landmark_2d_106": [[x, y], "… 106 points"], "landmark_3d_68": [[x, y, z], "… 68 points"],
            "embedding": ["… 512 floats, unit length"]}],
 "width": 1024, "height": 1536,
 "model": "insightface/buffalo_l", "precision": "fp32-onnx-cpu", "provider": "face-server"}
```

- `faces` (required): every face found, largest first; `[]` when there is
  none. A body with no `faces` key is a failure and the image stays
  pending.
- Per face, what the graph records: `bbox` four pixel numbers; `score`;
  `kps` five `[x, y]` points, in the order left eye, right eye, nose, mouth
  left, mouth right (`pan:landmarks`); `pose` pitch, yaw, roll in degrees
  (`pan:headPose`); `embedding`, the identity vector, written to a `.npy`
  beside the record and into the face index under the Face record's id,
  never into the graph.
- `age`, `sex`, `landmark_2d_106`, `landmark_3d_68` and anything else: kept
  whole in the saved answer beside the record, not read into the graph.
- `width`, `height`, `model`, `precision`, `provider`: optional, recorded.

**With `affect=true`.** The `face-affect` stage sends the same request to
its own `url` with one more field, `affect` = `true`. The answer is the face
answer above with two additions:

```json
{"faces": [{"bbox": [300.0, 150.0, 700.0, 600.0], "score": 0.9,
            "affect": {"features": ["… 1280 floats"],
                       "valence": 0.2, "arousal": 0.1,
                       "expression": {"anger": 0.05, "contempt": 0.05, "disgust": 0.05, "fear": 0.05,
                                      "happiness": 0.3, "neutral": 0.4, "sadness": 0.05, "surprise": 0.05}}}],
 "affect_model": "hsemotion/enet_b0_8_va_mtl"}
```

- `affect_model` (required): must be `hsemotion/enet_b0_8_va_mtl`. Any
  other value, or none, is refused: nothing is written and the whole stage
  waits ten minutes.
- `affect` on a face: `features` (exactly 1280 numbers), `valence`,
  `arousal`, and `expression` with the eight probabilities shown. Pan reads
  the main face only, the one with the largest box weighted by its score. A
  main face with no `affect` object is recorded as "no reading".

## caption

The caption stage posts JSON, not multipart. The body is an OpenAI
chat-completions request:

```json
{"model": "<the stage's model: name, as written>",
 "messages": [{"role": "user", "content": [
   {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,…"}},
   {"type": "text", "text": "<the prompt file's text>"}]}]}
```

- The image is a JPEG copy of the stored pixels, the same width and height,
  with no metadata.
- Every key of the stage's `extra_body` is added to the top level as
  written. `extra_body` may not set `model` or `messages`.
- The `Authorization` header is sent when the stage sets `auth`.

Pan reads `choices[0].message.content` as the caption text. The content may
be a string or a list of parts with `text` fields. Pan also reads
`choices[0].finish_reason`, `usage.prompt_tokens` and
`usage.completion_tokens` for its call log. The status codes are handled as
described under "Common to all six".

The text must be one JSON object whose keys are Pan property names. The
prompt Pan ships, `prompts/full-caption.default.md`, asks for exactly that.

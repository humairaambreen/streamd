# Streamd: default-player, AI service, dashboard and media-engine plan

Research date: **2026-11-30**. Status: **proposal, not implemented** unless explicitly listed as current. Prices are USD snapshots from official pages, not guaranteed quotes; verify model availability, billing units, terms and regional access before launch.

## 1. Executive decision

1. Keep local playback independent of accounts, internet access and AI subscriptions.
2. Opening a supported file from the OS should enter its player/viewer directly. Back returns to Home with the item in the library; it should not exit the app or silently keep audio playing.
3. Keep the existing libmpv backend. It already provides a broad media engine; adding libVLC just to obtain codecs would duplicate infrastructure.
4. Offer three explicit AI execution choices: **Offline**, **BYOK**, and **Streamd Cloud**. These are billing/privacy choices, not Fast/Exact/Accurate quality toggles.
5. Benchmark a low-cost pipeline: Groq Whisper Turbo ASR → paid Gemini Flash-Lite contextual translation → licensed hosted multilingual TTS. Compare stock voices against consented cloning. Gemma is an optional local text model, not a complete dubbing system.
6. Build the dashboard/control plane separately from GPU workers. Use durable jobs, server-enforced quotas and an auditable billing ledger before selling subscriptions.
7. Market cloud processing as encrypted in transit/at rest, not end-to-end encrypted from Streamd or the inference provider. Truly local processing is the first private option.
8. Resolve native dependency licensing and release packaging before a commercial distribution promise.

## 2. Saved baseline and actual current behavior

### Snapshot

- Repository: https://github.com/humairaambreen/streamd
- Current implementation checkpoint: **`b2f057d`**, pushed to `main` before this document was created.
- Package version remains **0.1.0**. The existing `v0.1.0` tag was not moved. A source push does not publish fresh installers: the release workflow publishes on version tags.
- Validation during this planning session: `cargo test`: **5 passed, 0 failed, 5 ignored**. Ignored tests include live network/model/dubbing tests. No new end-to-end audio-quality or cross-platform installer validation was performed.

### Default opening: verified source versus remaining work

| Area | Current evidence | Remaining work |
|---|---|---|
| Startup path argument | `src/main.rs` reads only `args().nth(1)`; existing photo enters `open_photo_path`, other local files enter `open_local_path`, HTTP(S) enters URL opening | Multiple files, argument parsing, native OS events and already-running-app delivery |
| Home item | Photos are inserted and persisted by `open_photo_path`; startup videos pass `add_to_home = true` through `activate_session` | Canonical source identity, duplicates, moved/unavailable files, privacy setting |
| Video Back | `finish_close_to_home` returns to Home and preserves a warm session; AI background mode can continue | Manual checks for pause/resume, overlays, fullscreen, source changes and failure paths |
| Photo Back | Viewer closing animation clears `photo_viewer` and returns Home | Manual checks on each image type and error path |
| Direct opening presentation | Startup requests viewer/player immediately | Video still uses the ordinary Home-to-player morph; no guarantee of a flash-free direct-entry scene yet |
| macOS association | `.github/workflows/release.yml` generates `CFBundleDocumentTypes` | Declaration alone does not prove Finder open-file Apple events reach the app. No explicit native event bridge was identified in the inspected source; verify framework behavior and implement if absent |
| Windows/Linux | Current release workflow ships ZIP/tarball artifacts | Windows installer/OpenWith registration and Linux desktop/MIME registration are not supplied by those packaging steps |
| Format coverage | Image Cargo features explicitly include BMP/GIF/JPEG/PNG/TIFF/WebP, plus separate SVG support in source | Association list also includes HEIC/HEIF/AVIF; do not advertise these as decoded successfully until a supported decoder is verified |

`file://` currently has only its literal prefix stripped at startup. That is not full file-URI parsing: percent encoding, authorities, Unicode and Windows paths need correct handling. A file extension being registered does not establish decoder support. Unsupported/corrupt files must produce an actionable error, not a promise to open “any” image/video.

### Current AI: experimental, not production-quality evidence

The current pipeline uses UVR separation, a custom acoustic speech detector, Whisper Turbo, a local llama-server translator and Chatterbox Q4, with installed fallback paths. Model manifest entries include Gemma 3, but installation/selection must be validated rather than inferred from a progress graph.

Known limitations to track:

- Speaker grouping uses pitch/zero-crossing/energy heuristics with a small speaker bank. It is **not robust learned diarization or overlapping-speech separation**.
- Fixed 30-second processing grids can split dialogue. Removing a per-clip trim does not solve all truncation: final stem duration and chunk-boundary placement can still lose turns.
- TTS token limits/repetition stops do not prove full sentence coverage.
- Broad Hindi string substitutions can change meaning or grammar; they are not a substitute for contextual Hindi/Hinglish translation evaluation.
- Background work is an in-process worker, not a persistent queue. Proxy URLs may expire when a media session is destroyed; cancellation/restart may briefly overlap workers.
- No measured guarantee of real-time inference on an M1 with 8 GB RAM, stable actor identity, perfect background preservation, or studio-quality audio.
- Live end-to-end test assumptions need updating to current chunk sizes/cache names before they can validate the current pipeline.
- Download completion needs artifact/hash/model-load validation, not only byte counts. Pack labels must reflect actual models/memory; identical packs are not meaningful hardware tiers.

## 3. Required default-player UX and OS integration

### User flow

```mermaid
flowchart TD
    A[OS opens file or URL] --> B[Normalize and validate open request]
    B --> C[Deliver to existing instance or launch app]
    C --> D{Supported media type}
    D -->|Photo| E[Open photo viewer directly]
    D -->|Video or audio| F[Open player directly]
    D -->|Unsupported| G[Show useful error]
    E --> H[Persist recent item locally]
    F --> H
    H --> I[Back returns to Home]
    I --> J[Show item with thumbnail and resume state]
```

Requirements:

- Centralize CLI, Finder/Explorer/file-manager events, drag/drop and dashboard deep links into a typed `OpenRequest` dispatcher.
- Add an entry origin such as `ExternalOpen` versus `HomeCard`: external opening should skip the card-expansion animation and never wait for a thumbnail or library scan before showing media.
- Queue early OS events until the renderer/engine is ready. Handle cold and warm starts, multiple files, spaces, non-Latin filenames, network shares, symlinks and revoked permissions.
- Use one primary instance by default. Forward requests through authenticated/permission-restricted local IPC, not an unauthenticated public port. Never interpolate media paths into a shell command.
- OS launch is not consent to upload media, clone a voice, download gigabytes of models or charge for AI.
- Back: dismiss the active overlay first; exit fullscreen as appropriate; then return to Home. Pause video/audio when returning Home unless the user explicitly selected Mini Player. Photos close normally. Window Close remains distinct from Back.
- Save playback position, thumbnail and recent item without blocking the UI. Keep AI job state separate from playback state. The user can choose whether an existing AI job continues in background.
- Do not scan/upload an entire parent folder just because a single file was opened. Sibling navigation should be local, bounded and configurable.
- Preserve anonymous/local operation. Add Clear history and an option not to save recent media; explain what filenames/path metadata are stored.

Platform tasks:

- **macOS:** validated document UTIs/content types, native open-file/open-URL events, warm-start dispatch, proper signing/notarization. Ad-hoc signing in the current workflow is not Developer ID notarization. Check framework event support before adding a competing app delegate.
- **Windows:** installer or MSIX capabilities, ProgIDs/OpenWith registration, quoted executable/path arguments, per-user installation. User chooses default apps through Windows; do not forcibly overwrite protected defaults.
- **Linux:** `.desktop` with appropriate `%f`/`%F` or `%u`/`%U`, accurate MIME list, icon installation, desktop database integration; user-controlled default selection and sandbox/portal testing where applicable.

Acceptance matrix: cold/warm launch × image/video/audio × each OS; repeated same-file open; multiple files; long/Unicode/encoded paths; unsupported/corrupt/missing files; media already playing; Home Back/resume; AI running; offline first run. Record actual visible behavior and time to first frame, without inventing latency targets from unit tests.

## 4. AI choices and published costs

### Research method

Official provider documentation, pricing, model cards and upstream license pages were fetched directly. Tavily/Exa tools were **not available**; no claim is made that those APIs were used. This is a targeted comparison, not an exhaustive market search or paid-provider benchmark. Pricing pages and terms can change independently; pin model IDs and record effective dates in the future provider registry.

### ASR / transcription

| Option | Published rate | Free status / caveat |
|---|---:|---|
| Groq `whisper-large-v3-turbo` | **$0.04/audio hour** | Actual free tier with account/model limits; no production capacity guarantee |
| Groq `whisper-large-v3` | **$0.111/audio hour** | Translation endpoint translates to English, not arbitrary target languages |
| OpenAI Whisper | **$0.006/minute = $0.36/hour** | No recurring free allowance verified |
| OpenAI `gpt-4o-mini-transcribe` | Estimated **$0.003/minute = $0.18/hour** | Token billing; minute rate is an estimate |
| OpenAI `gpt-4o-transcribe` / diarization variant | Estimated **$0.006/minute = $0.36/hour** | Evaluate word timing and diarization output requirements separately |

Groq free upload size is listed as 25 MB versus 100 MB on Developer. Paid speech requests have a 10-second minimum billing duration: many tiny requests can cost more than the headline audio-hour rate. Verify current free quotas in the account console instead of promising a particular number of free hours per user.

Sources: [Groq speech](https://console.groq.com/docs/speech-to-text), [billing](https://console.groq.com/docs/billing-faqs), [rate limits](https://console.groq.com/docs/rate-limits), [OpenAI pricing](https://developers.openai.com/api/docs/pricing.md).

### Contextual translation

Text input/output rates per **one million tokens**, respectively:

| Option | Input / output | Assessment |
|---|---:|---|
| Gemini 2.5 Flash-Lite | **$0.10 / $0.40** | Cheap baseline; free quota listed; check lifecycle before deployment |
| Gemini 3.1 Flash-Lite | **$0.25 / $1.50** | Candidate quality comparison; free quota listed |
| Gemini 3.5 Flash-Lite | **$0.30 / $2.50** | Current pricing page positions it for translation; free quota listed |
| DeepSeek `deepseek-flash` | **$0.15 / $0.60 off-peak; $0.30 / $1.20 peak**, uncached | Balance-funded API; no recurring free quota verified; confirm current model mapping and regional/privacy requirements |
| Local Gemma 3 / installed translation model | No per-call provider charge | Compute, RAM, electricity, downloads and engineering still cost money |

Gemini Batch can reduce prices where supported, but introduces asynchronous processing latency. Thinking/output tokens, retries and repeated scene context still count. Search grounding is unnecessary for ordinary dubbing and should be disabled by default to avoid extra cost and data disclosure.

**Important terms:** Gemini unpaid-service content can be used for improvement/human review; do not send sensitive/confidential/personal data to it. Standard paid services have different data-use treatment; Contributor discounted tiers can share data. API clients available in the EEA, Switzerland or UK must use Paid Services under the fetched terms. Age/application restrictions also require review. Do not pool free accounts or rotate keys to evade quotas.

Sources: [Gemini pricing](https://ai.google.dev/gemini-api/docs/pricing), [terms](https://ai.google.dev/gemini-api/terms), [DeepSeek pricing](https://api-docs.deepseek.com/quick_start/pricing).

### Speech synthesis and cloning

| Option | Published rate / allowance | Product limitation |
|---|---:|---|
| fal Chatterbox Multilingual | **$0.025/1,000 characters** | Endpoint marked commercial use; consent and actual endpoint terms still apply |
| Replicate Chatterbox Multilingual | Approx. **$0.0054/run** | Runtime/input-dependent estimate, not per minute; listing documents a 300-character request maximum |
| ElevenLabs Flash/Turbo | **$0.04/1,000 characters** list rate | Plan credit conversions vary; compare actual invoice rate |
| ElevenLabs Multilingual v2/v3 | **$0.08/1,000 characters** list rate | Premium candidate; evaluate actual language/voice/style support |
| ElevenLabs Free | Listed **10,000 standard or 20,000 Turbo-class characters** | Free output has **no commercial license**; attribution applies to permitted noncommercial publication |
| Gemini 3.8 Flash-Lite TTS | **$0.50/M text tokens + $6/M audio tokens** through Dec 31, 2026 | Listed output equivalent $0.009/generated minute, excluding text; Jan 1, 2027 rates double. Stock/controllable speech is not proof of arbitrary actor cloning |
| OpenAI TTS | Legacy `tts-1` $15/M characters; `tts-1-hd` $30/M | Fetched documentation marks legacy TTS including `gpt-4o-mini-tts` for Jan 6, 2027 shutdown; avoid a new long-term dependency without rechecking successor APIs |

ElevenLabs Starter was listed at $6/month; first-month promotions are not recurring prices. Paid commercial licensing is subject to terms and excludes Beta Services; upgrading later does not retroactively license output generated on Free. OpenAI custom reference-recording voices require eligible-customer access and consent recordings, not merely an arbitrary API key.

fal and Replicate should be budgeted as paid services: no guaranteed recurring free Chatterbox allowance was verified. Replicate per-run costs and character billing cannot be compared without common scripts and generated duration measurements. Character counting for Hindi, punctuation and Unicode must be checked against each provider's billing semantics.

Sources: [fal endpoint](https://fal.ai/models/fal-ai/chatterbox/text-to-speech/multilingual), [fal billing](https://fal.ai/docs/documentation/model-apis/pricing.md), [Replicate endpoint](https://replicate.com/resemble-ai/chatterbox-multilingual), [Replicate billing](https://replicate.com/docs/topics/billing), [ElevenLabs API pricing](https://elevenlabs.io/pricing/api), [commercial-license explanation](https://help.elevenlabs.io/hc/en-us/articles/13313564601361-Can-I-publish-the-content-I-generate-on-the-platform), [OpenAI TTS](https://platform.openai.com/docs/guides/text-to-speech), [custom voices](https://developers.openai.com/api/docs/guides/custom-voices.md), [Gemini TTS pricing](https://ai.google.dev/gemini-api/docs/pricing).

### Self-hosted / rented GPU alternatives

| Platform | Published examples | Interpretation |
|---|---:|---|
| RunPod Pods | A5000 24 GB **$0.27/hour**; RTX 4090 **$0.89/hour** | Availability/tier/region matter; idle instance time is real cost |
| RunPod Serverless | 24 GB L4/A5000/3090 group **$0.75/hour**; 4090 **$1.34/hour** | Billed worker runtime, not source-media or generated-audio hours |
| Modal | T4 **$0.5904/hour**, L4 **$0.7992/hour**, A10 **$1.1016/hour** | Converted from listed per-second GPU prices; CPU/RAM extra |
| Modal Starter | **$30 recurring monthly compute credits** | Not unlimited production; model-loading/warm-worker time bills, and token Model APIs are excluded from compute credits |

Modal's documented default warm period is 60 seconds. Model downloads/cold starts, retries, CPU separation, persistent volumes, storage and egress affect the total. No recurring RunPod free allowance was verified. A displayed rounded $0.00 model estimate is not evidence of free inference.

Recommendation: managed TTS for the first controlled beta; compare Modal scale-to-zero for intermittent custom models and RunPod Pods for sustained utilization. Do not pick a GPU solely from hourly price.

Sources: [RunPod pricing](https://www.runpod.io/pricing), [Modal pricing](https://modal.com/pricing).

### Offline model suitability and license checks

Gemma 3 1B is text-only with a 32K context; 4B supports text/image input with 128K context. Neither performs ASR or produces cloned speech. Google's instruction-tuned WMT24++ scores (1B 35.9 versus 4B 46.8) suggest a capacity difference, not a guarantee of good conversational Hindi. Family language coverage does not mean equal quality in every model/language.

Gemma uses custom terms, not MIT/Apache. Commercial use can be possible subject to restrictions and distribution/hosted-service obligations. Audit each exact GGUF conversion, upstream weights, tokenizer and runtime; quantization does not remove license obligations.

Upstream Chatterbox is MIT-licensed and lists multilingual cloning/watermarking, but its fetched repository notice says it was retired/unmaintained in August 2026. Treat the existing Q4 integration as a pinned experimental dependency; evaluate a maintained replacement before relying on it for paid service. Hosted implementations may differ from the local ONNX export.

Audit Whisper weights, translation weights including HY-MT, UVR checkpoint provenance/training restrictions, speaker embedding/diarization checkpoints and any fallback voices individually. Open-source inference code does not automatically license every checkpoint or reference recording.

Sources: [Gemma 3 card](https://ai.google.dev/gemma/docs/core/model_card_3), [Gemma terms](https://ai.google.dev/gemma/terms), [Chatterbox upstream](https://github.com/resemble-ai/chatterbox).

## 5. Cost model and proposed customer tiers

### Worked estimate, not a retail-price promise

Assume a 60-minute source, 50,000 translated characters, 15,000 input and 15,000 output translation tokens; these are illustrative, not fixed language ratios.

- Groq Turbo ASR: $0.040.
- Gemini 2.5 Flash-Lite translation: 0.015 × $0.10 + 0.015 × $0.40 = $0.0075.
- fal TTS: 50 × $0.025 = $1.25.
- **Subtotal $1.2975 per source hour**, before separation/diarization, storage, network, retries, premium voices, taxes, payment fees and support.
- With 3.5 Flash-Lite, the same text assumption costs $0.042; subtotal $1.332.
- ElevenLabs TTS at the listed character rates would be $2 or $4 for that script, before plan differences.
- If stock Gemini Flash-Lite TTS generates 30 minutes, listed promotional audio output is about $0.27 plus text; voice cloning/equivalence to actor-preserving dubbing is **not established**.

TTS often dominates this simple pipeline. A cheap translation model alone does not make complete dubbing free.

Use:

`job cost = ASR billed duration + translation tokens + TTS characters/audio tokens + separation/diarization compute + storage + egress + retries`

`self-hosted cost/output minute = total billed GPU/CPU/storage cost ÷ successful generated minutes`

`retail price floor = fully loaded variable cost ÷ (1 - target gross margin)`

Measure p50/p95 cost and failure/retry distributions. Reserve budget before dispatch; reconcile actual provider usage afterward. Cancellation can stop future work but cannot undo provider charges already incurred.

### Proposed tiers (allowances intentionally not promised yet)

| Tier | Proposed entitlement | Guardrails |
|---|---|---|
| Local Free | Playback, photos, local library; optional legally distributable offline models | No account required; user supplies hardware/storage |
| Cloud Trial | Small funded allowance for permitted voices/models | Verified account, hard duration/spend/concurrency limits, no automatic paid overage |
| Paid | Prepaid credits or subscription with bounded monthly credits, higher queue priority | Server authorization, transparent debit rules, no unlimited dubbing promise |
| BYOK | User-owned provider credentials; local orchestration or explicitly approved proxy | Provider charges separate; provider limits/terms remain applicable |
| Team, later | Shared budgets, roles, audit history, retention/region controls | Organization isolation; licensing and DPA review |

Start with prepaid credits to limit exposure. Do not assume third-party free quotas can fund a reseller product. Confirm provider permission for downstream-user processing; BYOK is not a workaround for prohibited use. Do not require purchasing Cloud to use one's own local media.

## 6. Hosted dashboard and app-connected architecture

### Suggested minimal stack (proposal)

- Web dashboard: a small TypeScript web app; choose a maintained framework at implementation time rather than adding it to this Rust repository now.
- Control API: Rust/Axum is consistent with the existing stack, but deploy it as an independent service, not inside the desktop player.
- Managed PostgreSQL for accounts, entitlements, jobs and immutable usage ledger; managed OIDC auth for login. Prefer fewer services before adding a dedicated Redis/queue service: a transactional Postgres queue can serve a small beta.
- Private S3-compatible object storage for explicit uploads and results; KMS/secret manager for backend credentials.
- CPU workers for probing/mixing and provider adapters; separate sandboxed GPU workers only where self-hosted inference is justified.
- Hosted payment checkout/customer portal. Payment provider selection, taxes, regional availability and fees need a separate commercial check; never store card details yourself.
- Development/staging/production separation, infrastructure configuration, budgets, monitoring, rollback and backups. No deployment/accounts/payment integrations are created by this document.

```mermaid
flowchart TD
    A[Desktop app] -->|OIDC login and short-lived token| B[Control API]
    C[Web dashboard] --> B
    B --> D[Postgres: entitlement and usage ledger]
    B --> E[Private object storage]
    B --> F[Durable job queue]
    F --> G[CPU orchestration workers]
    G --> H[Provider APIs or isolated GPU workers]
    H --> I[Quality checks and final mix]
    I --> E
    A -->|Authorized progress and signed result download| B
```

Keep raw local paths and the full local library off the service by default. A cloud job should upload only the required audio or consented reference snippets, not the entire film unless an explicitly justified feature requires it. A transcript-only cloud translation mode can keep audio local, while still disclosing the transcript to its provider.

### Authentication and app connection

- Desktop uses system browser OAuth/OIDC **Authorization Code + PKCE**, state and nonce, exact redirect validation and a supported native-app redirect mechanism. No embedded client secret in a desktop binary.
- For browser-to-app callbacks prefer claimed HTTPS links where supported or an ephemeral loopback listener restricted to loopback; validate state and PKCE. Custom schemes can be intercepted, so they cannot carry long-lived secrets.
- If a device-code flow is used instead, show the target account/device, expire codes quickly, rate-limit polling and require confirmation. Do not invent a reusable pairing secret.
- Short-lived scoped access tokens, rotated/revocable refresh tokens, explicit logout/device revocation. Dashboard session cookies Secure/HttpOnly/SameSite with CSRF protections.
- Store desktop credentials in macOS Keychain, Windows Credential Manager/DPAPI-backed storage, Linux Secret Service. Provide a safe session-only fallback where unavailable, not plaintext JSON.
- An app's signed-in status is not authorization to any job ID: every endpoint rechecks tenant ownership and entitlement.

### Small API contract

- `GET /v1/me`, `/v1/entitlements`, `/v1/provider-capabilities`.
- `POST /v1/jobs/estimate` returns versioned prices, estimated upper bound, required consent and expiry.
- `POST /v1/uploads` issues short-lived, size/type-limited upload authorization.
- `POST /v1/jobs` validates source ownership, options, consent and atomic budget reservation; accepts an idempotency key.
- `GET /v1/jobs/{id}`, authorized SSE progress with reconnect/event sequence support, and `POST /v1/jobs/{id}/cancel`.
- Authorized result URL creation and `DELETE /v1/jobs/{id}` with retention/deletion semantics.
- Credential creation/revocation if proxy BYOK is supported; never return stored secret values.
- Billing webhook endpoint verifies signatures and replay windows; events process idempotently and update entitlements transactionally. Client receipts/screenshots never grant credits.

### Data and durable jobs

Tables/entities: users, organizations/memberships (later), devices, entitlements, credit grants, usage reservations/debits/refunds, jobs, segments, artifacts, consent records, encrypted provider credentials and security audit events.

Job state machine: `created → awaiting_upload → queued → running → validating → completed`, with explicit `cancel_requested`, `cancelled`, `failed`, `expired` states. Define retryability and terminal-state transitions.

- Claim jobs with leases/heartbeats. A crashed worker must not permanently orphan jobs or double-charge credits.
- Segment manifest records source fingerprint, timestamps, speaker map, source/target language, exact model/checkpoint/prompt versions, generation settings, artifact checksums and per-stage status.
- Cache hashes include all behavior-changing settings. Reuse only authorized tenant artifacts; do not leak cross-tenant media through deduplication.
- Idempotency applies to job creation, provider submission where supported, webhook handling and ledger settlement. Worker retries cannot blindly duplicate expensive TTS requests.
- Persist output before publishing completion. Downloads verify length/hash and use atomic final rename.
- Local jobs need their own durable manifest; they must not depend on an ephemeral playback proxy. Graceful cancellation joins/settles workers before a conflicting restart.

## 7. Encryption, privacy and security requirements

### Honest privacy modes

| Mode | Who can access content during processing? |
|---|---|
| Offline only | Local device/runtime; no cloud upload by the AI feature |
| Direct BYOK | Chosen provider receives required payload; Streamd backend need not receive it |
| Proxy BYOK | Streamd worker and chosen provider receive required payload |
| Managed cloud | Streamd processing services and selected subprocessors receive required payload |
| Client-encrypted storage only | Storage service sees ciphertext; cloud inference requires an authorized decryption step |

TLS + encrypted disks/object storage are **not E2EE** against the inference service. Ordinary GPU inference requires plaintext in worker memory. Confidential-compute/attestation may reduce trust but is additional research, not a present guarantee; it does not make unrelated downstream APIs blind to their inputs.

### BYOK

Offer direct-to-provider desktop requests first when compatible. Keep keys in the OS credential store; redact them from logs, crash reports and process arguments. A dashboard can store provider choice without syncing the secret.

If users explicitly enable hosted/proxy BYOK: envelope-encrypt credentials using KMS, isolate per tenant, restrict decrypt to relevant workers, audit accesses, support revoke/rotate/delete, and explain that the worker can decrypt/use the key. Do not call this zero-knowledge storage. Prefer scoped provider tokens/OAuth where available. Never use one tenant's credentials for another tenant's jobs.

### Provider retention/data-use snapshot

- **Groq:** default inference-content handling has reliability/abuse exceptions; documentation describes retention up to 30 days in those cases and customer-enabled ZDR. Retained data is US-hosted. [Controls](https://console.groq.com/docs/your-data).
- **OpenAI API:** no training by default; endpoint-specific retention differs. Documentation lists no retention for transcription/translation, versus abuse-log retention for speech generation; custom voices persist until deleted. [Controls](https://platform.openai.com/docs/guides/your-data).
- **Gemini:** unpaid versus standard paid versus Contributor data-use terms differ; show the selected service's policy before disclosure. [Terms](https://ai.google.dev/gemini-api/terms).
- **ElevenLabs:** do not assume paid means ZDR; general policy includes training uses/opt-out and restrictions on minors' voice data. Processor agreements can differ. [Privacy](https://elevenlabs.io/privacy-policy).
- **Replicate:** API prediction inputs/outputs/logs are deleted after one hour by default; web-created predictions can persist. Download to private storage promptly. [Retention](https://replicate.com/docs/topics/predictions/data-retention).
- **fal:** request payload retention is listed as 90 days by default. `X-Fal-Store-IO: 0` disables request-history payload storage, not all CDN files or deployment logs; configure media expiration separately and confirm endpoint coverage. [Retention](https://fal.ai/docs/documentation/model-apis/media-expiration.md).
- **DeepSeek:** API-specific no-training/ZDR guarantees were not established by the fetched general policy; an attempted API-specific policy URL failed. Do not send confidential workloads until terms/data location are reviewed. [General policy](https://cdn.deepseek.com/policies/en-US/deepseek-privacy-policy.html).

These statements describe documentation, not an independently audited guarantee. Disclose subprocessors, data location, deletion windows and backup exceptions; maintain a DPA where needed. A delete operation cannot retroactively undo provider training already permitted under prior terms.

### Security checklist / release gates

- TLS externally and for internal sensitive traffic; private buckets, least-privilege IAM, encryption at rest, short-lived signed URLs scoped to one artifact. Signed URLs are bearer credentials: avoid logging/query-string leakage.
- Server-side tenant authorization for every row/object/job, tested against cross-account access. Web RLS can supplement, not replace, endpoint checks.
- Atomic per-user/org quota reservation; concurrency limits; provider budget ceilings; bot/abuse controls. Provider outages cannot cause uncontrolled paid fallback.
- No arbitrary server fetch of user-supplied URLs. Prefer uploads initially. If URL ingestion is added, block private/loopback/link-local/metadata destinations, revalidate DNS and every redirect, restrict schemes/ports/protocols and enforce egress policy. Media manifests can reference nested URLs and need the same policy.
- Treat media/subtitles as hostile: sandbox ffmpeg/model parsers, no shell execution, resource/time/file-size limits, updated dependencies, container filesystem/network restrictions. Do not let untrusted playlists access local files or internal services.
- Treat transcripts as untrusted LLM data, not instructions. Translation has no tools/secrets; validate structured output, segment IDs, timing, target language and size.
- Bind local model/HTTP services to loopback, protect sensitive endpoints, validate origin/auth where applicable, disable network exposure by default. Local ports are not automatically trusted.
- No media, tokens, URLs with credentials, voice samples or full transcripts in ordinary telemetry. Opt-in diagnostics with clear redaction.
- Voice cloning requires appropriate rights and explicit permission; owning a film file is not automatically permission to commercially clone actors. Offer licensed stock voices when consent is unavailable, preserve disclosure/watermarking, provide abuse reporting/deletion and review age restrictions.
- Pin model/runtime artifacts with hashes and provenance; safe archive extraction, signed release manifests, dependency inventory/SBOM and notices. No downloaded executable should be trusted based only on filename or download progress.
- Restore-tested backups, secret rotation, audit access controls, incident response and deletion testing before general availability.

## 8. Dubbing quality architecture and evaluation

Target: conversational Hindi/Hinglish with context, stable per-speaker voices, fast dialogue handling and preserved ambience. This is a goal, not the state of the checkpoint.

Pipeline:

1. Probe/demux audio locally where possible; detect existing dialogue/music/effects tracks. A genuine M&E stem is preferable to reconstructing one from a mixed soundtrack.
2. Separate dialogue and ambience only when needed; measure separation artifacts. No separator guarantees 100% original-background preservation.
3. Timestamped ASR plus word-level alignment; retain confidence and uncertain spans. Detect non-speech, names, numbers and code-switching.
4. Learned diarization/embeddings with stable scene/global speaker mapping; detect overlaps and represent simultaneous turns explicitly. Verify model/checkpoint licenses. A pyannote-family or other embedding pipeline is an evaluation candidate, not an already-selected implementation.
5. Translate scene-sized groups with speaker identity, previous context, relationships, glossary and duration hints. Preserve ordinary English loanwords where natural; avoid blanket replacements. Allow human correction of source and translated text.
6. Generate each consented/stock speaker voice from clean reference material, with bounded style controls. Cache references securely and never train/clone silently.
7. Re-transcribe generated speech and check content/language/coverage; flag missing endings, repetition or hallucinated speech. Re-ASR is a useful signal, not a perfect quality oracle.
8. Fit timing via duration-aware rewrites and limited high-quality time stretching; retry or adjust placement across chunk boundaries rather than hard-cutting words. Maintain an absolute timeline and overlap/crossfade margins.
9. Mix with the retained ambience using loudness/true-peak management; test stereo/surround handling and clipping. Keep source audio selectable and store the dub as a separate track/artifact.
10. Resume/export using a durable versioned job manifest. Seek priority must not invalidate final timeline coverage.

Evaluation set: licensed/consented clean speech, arguments, overlapping voices, whispers, music, accents, rapid jokes, emotional scenes, Hindi/English code-switching, more than four speakers, silence and chunk-edge turns. Separate source-ASR, translation, voice and timing errors.

Measure WER/CER, name/number accuracy, omissions/hallucinations, diarization DER/JER and speaker swaps, overlap coverage, human bilingual naturalness/meaning ratings, TTS intelligibility, timing drift, truncation count, clipping/loudness, background artifacts, memory, first-result latency, real-time factor, successful cost/minute and retry rate. Compare identical scripts across local/cloud candidates with blinded listening where practical.

Do not use speaker-similarity metrics alone as proof of consent or naturalness. Set release thresholds after a measured baseline; publish limitations. On an 8 GB M1, benchmark sequential model loading and bounded caches before offering any “works live” claim.

## 9. VLC, dav1d, FFmpeg and streaming reuse

### What is open source and what can be reused?

| Component | Role | Licensing boundary |
|---|---|---|
| VLC application | Complete player UI/application | GPLv2-or-later, with some combinations requiring GPLv3; inspect release/file licenses |
| libVLC | Embeddable modular playback/streaming engine | LGPL 2.1 engine interface; plugin/dependency licenses still matter |
| mpv/libmpv | Existing Streamd playback engine | GPLv2-or-later by default; an LGPL 2.1-or-later build is possible with GPL-only code excluded and compatible dependencies |
| FFmpeg | Codec/demux/filter/network infrastructure | Generally LGPL default; `--enable-gpl` changes licensing, `--enable-version3` affects versions; `--enable-nonfree` can make builds unredistributable |
| dav1d | AV1 software decoder | BSD-2-Clause; not a complete player or all-codec library |

**Yes, VLC is open source and commercial use is possible, but it is not a license-free grab bag of codecs.** Copying VLC application code, embedding libVLC, and using dav1d are different choices with different obligations. VideoLAN repositories each have their own licenses.

Examples: x264/x265 are encoders, not prerequisites for all H.264/HEVC decoding. Avoiding them can help build licensing but does not settle codec-patent exposure. dav1d converts AV1 packets into video frames; it does not demux MKV/MP4, decode every audio/video codec, fetch HLS or implement playback synchronization. FFmpeg/mpv may already use it when built with the dependency.

Recommendation: keep libmpv; add libVLC only if a tested requirement such as particular casting/network/stream-output behavior justifies a backend prototype and added plugin packaging. Rust-level dynamic loading does not itself exempt an in-process application from GPL obligations.

### Current release audit required

The workflow downloads a latest third-party Windows libmpv archive, builds the macOS bundle from Homebrew mpv and libraries, and copies Ubuntu libmpv for Linux. These are not verified LGPL-only build paths. Homebrew's fetched formula does not request `-Dgpl=false`; do not assume its bundled dependencies permit a proprietary distribution. Linux packaging also does not copy the complete native dependency closure.

Choose either:

- A GPL-compatible application/release model with complete corresponding source and required notices; or
- A controlled, audited LGPL-compatible libmpv/FFmpeg/dependency build, with exact versions/configuration and all required notices/source/replacement rights.

Dynamic linking is helpful for an LGPL compliance route but is not sufficient alone. Include license texts, attribution, exact source and modifications/build scripts through a compliant mechanism, and allow compatible library replacement as required. Signing/app-store restrictions can complicate this. A DLL can itself statically link dependencies. Obtain legal review for distribution; publicly visible source without an explicit appropriate license is not the same as granting redistribution rights.

Pin binaries, hashes, build flags and source revisions; produce an SBOM/third-party notices and matching source archive for each release. Audit fonts, model weights, ffmpeg tools and downloaded AI runtimes as well as libmpv.

### Streaming URLs

Suitable libmpv/FFmpeg builds can cover HTTP(S), HLS, MPEG-DASH, RTSP/RTP, RTMP and UDP/multicast; optional libraries enable SRT/RIST and other transports. HLS/DASH are manifests/segment formats, not codecs. Actual decoder, demuxer, TLS, encryption and protocol capabilities depend on the shipped build.

Current Streamd's custom HTTP range/cache engine is not proof that every one of these native protocols can pass through it. Plan a source router:

- Seekable direct HTTP file → current cache engine when appropriate.
- HLS/DASH/live/network transport → native backend path where supported, respecting authorization and buffer policy.
- Website URL → permitted extractor flow, such as yt-dlp, with explicit treatment of cookies, credentials and URL expiry.

Test live/VOD seeking, discontinuities, alternate audio/subtitles, authenticated requests, bandwidth adaptation, cancellation and long-running stability. Scope headers/cookies to the intended origin, and never log secrets. No backend makes arbitrary website URLs or protected subscription content universally playable.

Neither ordinary libmpv nor libVLC is a drop-in Widevine/FairPlay/PlayReady client. HTTPS or decrypting a stream with an authorized available key is not commercial DRM integration. Use provider-approved platform/browser/SDK paths for protected content; do not promise a VLC switch will unlock it.

Copyright licensing and codec patents are separate. GPL/LGPL/BSD compliance does not guarantee H.264/HEVC/AAC or AV1 patent clearance in every jurisdiction. VideoLAN's French legal position is not global immunity; dav1d itself does not grant special AV1 patent rights. AOM's patent license is separate and conditional. Commercial distribution requires jurisdiction/product-specific advice.

Official sources:

- [VLC repository](https://github.com/videolan/vlc), [libVLC](https://www.videolan.org/vlc/libvlc.html), [VideoLAN legal](https://www.videolan.org/legal.html).
- [dav1d](https://github.com/videolan/dav1d), [VideoLAN repositories](https://github.com/orgs/videolan/repositories), [VLC module configuration](https://raw.githubusercontent.com/videolan/vlc/master/configure.ac).
- [mpv licensing](https://raw.githubusercontent.com/mpv-player/mpv/master/Copyright), [Homebrew formula](https://raw.githubusercontent.com/Homebrew/homebrew-core/master/Formula/m/mpv.rb).
- [FFmpeg legal](https://ffmpeg.org/legal.html), [FFmpeg license details](https://raw.githubusercontent.com/FFmpeg/FFmpeg/master/LICENSE.md), [LGPL 2.1](https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html).
- [mpv protocols](https://mpv.io/manual/master/#protocols), [FFmpeg protocols](https://ffmpeg.org/ffmpeg-protocols.html), [HLS](https://ffmpeg.org/ffmpeg-formats.html#hls), [DASH](https://ffmpeg.org/ffmpeg-formats.html#dash).
- [Widevine overview](https://developers.google.com/widevine/drm/overview), [AOM patent license](https://aomedia.org/license/patent-license/).

## 10. Phased delivery and acceptance gates

### Phase 0 — preserve and establish truth

- [x] Commit/push current source checkpoint before planning.
- [x] Run existing non-ignored tests; record ignored coverage honestly.
- [ ] Refresh README's obsolete ephemeral-data claims to distinguish library, downloaded models, AI artifacts and temporary playback files after actual lifecycle review.
- [ ] Update stale live tests and reproduce a current end-to-end dub with consented media.
- [ ] Choose application/native distribution licensing; inventory exact binaries and checkpoints.

Gate: reproducible baseline, known failures recorded, no unsupported accuracy/security claims.

### Phase 1 — dependable default player

- [ ] Unified open-request dispatcher, direct-entry presentation, robust URI/path parsing.
- [ ] macOS cold/warm open events, Windows association installer, Linux desktop integration.
- [ ] Single-instance request forwarding and safe unsupported-format behavior.
- [ ] Back/Home/library/resume/privacy acceptance tests on all target platforms.
- [ ] Fix image association/decoder mismatch and validate native package dependency closure.

Gate: double-click/open-with works offline and never requires account/AI setup.

### Phase 2 — trustworthy offline jobs and quality benchmark

- [ ] Durable manifests, source lifetime independent of playback, joined cancellation.
- [ ] Speaker/overlap/alignment evaluation, no chunk-end sentence cuts, synthesis coverage checks.
- [ ] Validate installed artifacts and model-load success; meaningful hardware pack labels.
- [ ] Benchmark local translator and maintained multilingual TTS alternatives on 8 GB and higher-memory hardware.

Gate: measured quality/cost/performance; retries/resume survive app restart; no silent missing turns in the evaluation set.

### Phase 3 — desktop BYOK beta

- [ ] Provider capability adapter interface for ASR, translation and TTS; versioned model selection and deprecation handling.
- [ ] OS keychain integration, direct-provider requests where possible, explicit upload/consent UI.
- [ ] Preflight estimates, spend caps, provider errors, rate-limit handling and redacted diagnostics.
- [ ] Compare low-cost stock voices versus consented clone options; no unapproved fallback upload.

Gate: revoked keys fail safely, cancellation/account limits work, privacy modes are accurate.

### Phase 4 — hosted control plane and funded pilot

- [ ] OIDC/PKCE login, dashboard, database, object storage and durable worker deployment.
- [ ] Entitlements, atomic reservations, immutable ledger, idempotent signed billing webhooks.
- [ ] Private uploads/results, tenant-isolation tests, retention/deletion and secrets management.
- [ ] Small explicitly funded trial, abuse limits and provider-wide budget circuit breakers.

Gate: payment replay/worker retries do not double-grant/debit; account A cannot access account B; load/cost limits and backup restore tested.

### Phase 5 — paid launch and optional own-GPU inference

- [ ] Choose allowances/prices from real p95 costs, not nominal model rates.
- [ ] Evaluate GPU break-even, cold starts, utilization and operator burden against managed endpoints.
- [ ] Provider contracts/commercial rights, voice consent, regional privacy obligations and legal review.
- [ ] Signed/notarized releases, source/notices compliance, monitoring, incident response and documented support policy.

Gate: commercial/legal/security sign-off, measured reliability and sustainable margins.

## 11. Decisions still required

1. GPL-compatible distribution or controlled LGPL-compatible native stack?
2. Initial language pair(s), stock voices versus permissioned cloning, and required quality bar?
3. Where may customer data be processed, for how long, and under which provider contracts?
4. Direct desktop BYOK first (recommended), or hosted key vault/proxy from day one?
5. Trial funding limit, prepaid versus subscription credits, supported countries and payment provider?
6. Is the first AI release offline/asynchronous only, or is a measured near-live mode truly required?

No dashboard, billing integration, hosted GPU service, new API key or default-app fix was implemented by the initial planning task. The follow-up changes below address specific dubbing/cache and stream-routing defects, not all phases above.

## 12. Follow-up: reliable caching, current codecs, channels and identity

### Implemented after the initial checkpoint

- Background dubbing selects the original HTTP source instead of relying on a playback-session loopback URL that disappears when switching media. This is not a persistent offline source snapshot: expiring links, authentication headers and provider outages can still fail.
- Restart scans the whole zero-based chunk grid, preserving earlier completed chunks instead of rebuilding only from the new playhead onward. Missing sections are prioritized from the initial playhead forward, then earlier holes. Seek-driven reprioritization remains future work.
- Cached chunks are checked for duration, audio stream and decode success. Splicing keeps absolute time, inserting silence for uncovered gaps instead of concatenating later dialogue into the wrong time position. Only contiguous coverage is advertised as ready.
- Successful output has an atomically published per-source/language manifest. Per-video in-memory results survive another job starting; disk results can be looked up at the saved resume position on a background thread and reattached on reopening. Outside known cached coverage, inactive-job playback switches back to original audio rather than claiming silence is a dub.
- Speaker IDs, pitch and centroid metadata persist alongside reference clips. Encoded Chatterbox prompt tensors persist with reference-content and model-artifact identity checks; invalid/corrupt entries fall back to encoding. This avoids unnecessary reference encoding, **not speech generation for new text**. Model sessions still load, and actor identification remains heuristic, not robust diarization.
- In-process per-cache-directory ownership prevents a cancelled/restarted worker from writing the same job's files concurrently. There is no cross-process worker lock or multi-job durable scheduler yet.
- Background status is visible while watching a different video, with actual completed/total cached-section counts and current stage; background failures produce a message instead of disappearing silently.
- HTTP manifest candidates (HLS/M3U8 and DASH by URL path/MIME) bypass the finite-file cache so the native engine keeps original URL context. Generic M3U catalogs, extensionless generic-MIME manifests, scoped authentication-header forwarding and live playback integration tests are still outstanding.

Cache limitations: existing v11 chunk keys still omit original-audio bleed and exact model/prompt settings; local path identity is not a content fingerprint. Reuse may mix previously selected backend output. Do not claim settings-correct regeneration until a versioned configuration/source identity and explicit migration policy are implemented. Disk lookup validates by decoding and can consume CPU, although it is off the UI thread. Old outputs are retained; automatic eviction/size limits remain future work. Voice-prompt model identity uses artifact sizes/mtimes plus manifest hashes, not authenticated full weight hashing. These are cache invalidation checks, not security signatures.

Validation of these code changes includes synthetic local-audio/cache tests, not proof of natural Hindi or stable actor identity in a film. A real media-switch/restart listening test is still required.

### Latest FFmpeg: can Streamd stay newer than VLC?

Yes, Streamd can ship an independently updated media stack. The official [FFmpeg download page](https://ffmpeg.org/download.html), fetched 2026-11-30, lists **9.1**, released November 20, as the latest 9.1 stable release. Local commands in this workspace report:

- `ffmpeg -version`: **9.1**.
- `mpv --version`: **0.42.0**, compiled against FFmpeg 9.0.2 and reporting **9.1 runtime** libraries.

This shows that the local system already has a recent runtime; it does not establish which library the desktop loader selects from a packaged build, what every release contains, or which VLC builds use which version. Do not advertise that VLC categorically lacks these codecs without testing a specific VLC artifact.

Two independent update tracks are required:

1. **Playback:** libmpv plus its matched libavcodec/libavformat/libavutil and other dependency closure. Major ABI changes require a matching rebuild; never download arbitrary latest shared libraries into an old bundle.
2. **AI/utility tools:** separate `ffmpeg`, `ffprobe` and yt-dlp executables, resolved from a controlled application/runtime directory rather than assuming PATH.

Proposed updater: stable channel by default, opt-in preview; signed versioned platform manifests with hashes, exact sources/build flags/licenses; staged download and capability/ABI checks; atomic activation only after playback/model jobs release the old runtime; rollback on smoke-test failure. Test common codecs, hardware acceleration, subtitles, HLS/DASH, malformed media and dubbing output compatibility. No executable auto-updater was added in this change.

To outperform VLC, prioritize measurable reliability, navigation, accessibility, efficient resource use and dubbing quality. A newer FFmpeg version alone neither provides channel browsing nor guarantees better playback.

### Why a URL can produce hundreds of channels

A provider's URL often returns an **M3U/IPTV channel catalog**: metadata plus one stream URL per channel. VLC displays that list. It is not discovering all TV channels from any arbitrary URL. A stream may require a paid account/valid credentials, may expire, or may be geo-restricted. Support authorized sources; do not embed unlicensed paid-channel lists or promise DRM bypass.

Do not conflate:

- M3U/M3U8 catalog: independent channels, optional `tvg-id`, `tvg-name`, `tvg-logo`, `group-title` and per-source header directives.
- HLS master: variants of one stream.
- HLS media playlist: segments of one stream.
- XMLTV: programme-guide metadata, not the stream itself.
- Provider-specific login/API: a separate integration, not generic URL magic.

Channel-browser implementation slice (not implemented yet):

1. Add **Open playlist / Add channel source** alongside ordinary URL open.
2. Fetch bounded content with timeout, entry/size limits, cancellation and correct final redirect URL handling; do not classify solely by `.m3u8`.
3. Parse catalogs into a separate remote-source/channel model, resolve relative URLs, retain display names/groups and sanitize metadata. Do not turn HLS segments/variants into TV channels.
4. Searchable group/channel list, favourites, recent channels, source refresh and actionable offline/authentication errors; clicking opens a single channel directly in the player.
5. Pass explicitly allowed per-source headers to the native engine and clear them between sources; do not execute arbitrary playlist-provided backend options. Warn before allowing private-network targets and never allow a remote catalog to open arbitrary local files.
6. Optional EPG/XMLTV and catch-up support only after playback/navigation is reliable. Parse XML safely and bound decompression/download sizes. Protect credential-bearing source URLs in storage, logs, thumbnails and telemetry.
7. Tests with an authorized sample catalog, relative URLs, a live HLS master/media playlist, redirects, expired credentials, malformed entries, 1,000+ channels and source deletion.

### Rebranding direction (decision pending)

The product is becoming a **native media workspace**: local images/audio/video, network playback, channels, language tracks and optional AI tools. Avoid a name that promises only streaming or only dubbing.

Unscreened creative candidates:

| Candidate | Direction |
|---|---|
| **Veyra** | Broad, premium media identity; room for future tools |
| **Orvia** | Neutral umbrella for playback, library and language features |
| **Framefold** | More descriptive: bring diverse media into one workspace |
| **Scenra** | Scene/media-oriented, without tying the app to one AI model |

These are ideas, **not trademark/domain/app-store availability claims**. Check relevant trademarks, search conflicts, package/repository names, domains and pronunciation in target languages before choosing.

Do not rename bundle IDs, data directories or signing identity casually. A rebrand must migrate existing library paths, models, dub manifests, credentials, file associations, deep links and update trust without deleting user data or downloading models again. Keep stable internal IDs where practical; change display name first, then perform an explicit tested migration if internal names must change. No rename was performed in this follow-up.

## 13. Remote Sources v1 implementation follow-up

The previously proposed channel/catalog import now has an initial implementation: `src/sources.rs` plus Home **Add source**, persistent source folders, existing global title/group search and per-folder **Refresh**. It supports bounded public-HTTPS M3U catalogs and a strict static JSON v1 schema. Matching media URLs keep playback progress. It does not recursively crawl sub-catalogs or integrate arbitrary provider APIs.

See [REMOTE_SOURCES.md](REMOTE_SOURCES.md) for the exact hosting schema, import limits, user workflow and threat model. HTTPS/public-IP validation and DNS-pinned fetching are implemented for the source path. Native manifest subrequests remain outside complete policy enforcement; do not advertise the feature as fully sandboxed or tracker-free. Neither uBlock Origin nor adblock-rust has been added. URLs still use the existing unencrypted local library storage, so secret-bearing links are not appropriate until credential storage is implemented.

The inspected Vidy homepage documents an iframe player and explicitly no catalog; it is not integrated as a native source. Prefer documented M3U/JSON or authorized media-server APIs rather than executing site scripts/extracting undocumented streams. Next security milestone is enforcement over native nested requests plus credentials isolation, followed by native filter-list integration with audited licenses. Source-specific authentication, LAN permission, nested folders, pagination, artwork and programme guides remain future work.

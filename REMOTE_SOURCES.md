# Remote sources: a URL becomes a library folder

## Videos from a web page

Paste a public HTTPS page URL on Home and click **Play** or press Enter. Playback starts with the first or remembered video. Use Previous and Next to cycle through that page, or go back to select a video from the folder. Refresh rescans the page. URLs are saved locally without encryption.

Streamd reads static HTML (UTF-8, up to 2 MiB). Each `<video>` is one queue item. Up to four distinct public HTTPS encodings from `src`, `data-src` and nested `<source>` tags are tried in order if opening fails. The library stores alternatives alongside the primary URL. This retries failed probes, not later decoder errors. For direct media links use Play.

Without usable video tags, Streamd looks for JSON-LD VideoObject content URLs, media metadata, download links and literal stream addresses. If none are found, it can fetch one level of player embeds (up to three in parallel, six seconds each, using the catalog network policy). These requests contact third-party hosts without your cookies, referrer or custom headers. This static lookup does not execute scripts. If discovery fails, Play and Save try `yt-dlp`. Known providers such as YouTube go directly to mpv's extractor. The initial URL and external tools are not sandboxed; use trusted links. A single discovered video opens directly without creating a folder. For multiple videos, use the existing folder carousel and Previous/Next controls. When yt-dlp identifies a single combined HTTPS file, Streamd tries the chunk engine first; playlists and split tracks stay with mpv. Home → More options → Save Offline uses the first resolved video. For another page video, select it first and save from the player. HLS/DASH downloads need `yt-dlp` and may need `ffmpeg`.

## Browser-free page discovery

Streamd does not launch a browser or use a browser profile. Its Rust parser reads `<video data-setup>`, embedded `application/json` player configurations, and thumbnail tracks. For a single video discovered this way, media and preview requests can include the public page origin as `Origin` and `Referer`, without the page path, query or cookies.

The native parser does not execute page scripts. Play and Save Offline can use `yt-dlp` for supported sites. If neither method finds media, use a direct video, HLS or DASH link.

Previous and Next navigate playlists, folders and queued media without guessing URLs. Cancel or press Esc to keep the current video while a new source resolves. Timeline previews use discovered thumbnail WebVTT tracks or FFmpeg when available. Structured JSON playlists remain supported without a browser.

## Importing catalogs

1. On Home, paste the URL of a **public HTTPS M3U channel catalog or Streamd JSON v1 catalog** into the existing URL field.
2. Click **Play**. Automatic catalog detection uses the `.m3u` and `.json` URL path extensions.
3. The catalog appears as a library folder. Browse its entries or use the existing Search control. Group names are included in item labels and are searchable too.
4. Select an entry to play it with the native player. Back returns to the library/folder.
5. Inside the source folder, click **Refresh** to fetch an updated catalog. Matching media URLs retain their playback progress and remembered selection.

Imports run on a background worker. Escape discards the pending import result; opening other media also discards it. The bounded network operation may still finish before its deadline. An unsuccessful refresh does not replace the existing folder.

This version imports a **flat catalog into one folder**. It does not recursively crawl websites, follow arbitrary sub-catalogs, fetch posters, execute provider plugins, or implement a remote search API. Search is over already imported item/group names, not an unlimited server-side collection.

## Host your own catalog

Host a static JSON document on a public HTTPS server with a valid certificate on port 443. The media URLs must also meet the public-HTTPS policy. Relative entries resolve against the final catalog response URL.

Example schema (illustrative URLs; replace them with media you have permission to serve):

```json
{
  "version": 1,
  "name": "My media library",
  "items": [
    {
      "name": "Nature Live",
      "group": "Channels",
      "url": "https://media.example.org/live/nature/index.m3u8"
    },
    {
      "name": "My short film",
      "group": "Movies",
      "url": "https://media.example.org/movies/short-film.mp4"
    },
    {
      "name": "Another film",
      "url": "./media/another-film.mp4"
    }
  ]
}
```

`version`, `name`, and `items` are required. Each item requires `name` and `url`; `group` is an optional nonempty string. Unknown fields and explicit `group: null` are rejected. Names/groups are limited to 256 characters and cannot contain control characters. Duplicate normalized URLs are collapsed.

Limits: **2 MiB per document, 10,000 entries before deduplication, three catalog redirects, and a 20-second import deadline**. DNS lookups have their own shorter timeout. In a JSON catalog every entry must be a valid public HTTPS URL, otherwise the import is rejected. M3U playlists commonly mix in plain-HTTP or malformed streams, so those entries are skipped and counted (shown after import) instead of rejecting the playlist; an M3U with no valid entries is rejected. Each entry's host is resolved and checked against the public-address policy again immediately before it is played.

No server software specific to Streamd is required for this static format. A local/LAN media server, authenticated Jellyfin server, or provider-specific API needs a separate adapter/permission design; the initial public-source feature deliberately does not connect to private addresses or arbitrary ports.

## M3U / IPTV catalogs

Example:

```m3u
#EXTM3U
#EXTINF:-1 group-title="News",My News Channel
https://media.example.org/news/index.m3u8
#EXTINF:-1 group-title="Movies",My film
https://media.example.org/film.mp4
```

UTF-8 M3U catalogs support entry titles, `group-title`, `#EXTGRP`, relative URLs and duplicate removal. Provider header/options directives are not executed. Logos and EPG URLs are not fetched.

**An HLS playlist is not a channel catalog.** An HLS master lists renditions; an HLS media playlist lists segments. Documents with HLS `#EXT-X-…` tags are rejected by the catalog importer so their segments are not imported as channels. Use the ordinary URL Play action for an individual HLS/DASH stream. A catalog entry may point to an individual HLS stream.

## What the linked Vidy site provides

The public [Vidy documentation](https://www.vidy.st/), inspected 2026-11-30, documents iframe player routes such as `/movie/{tmdbId}` and `/tv/{tmdbId}/{season}/{episode}`. It explicitly states that it has **no catalog**; the embedding site supplies titles/artwork/watchlists.

Those iframe URLs are **not documented M3U/JSON catalogs or direct-media endpoints**. This implementation does not integrate Vidy, render its iframe, execute its JavaScript, extract undocumented stream URLs, or infer a movie collection from its homepage. A compatible provider needs a documented, permitted catalog and native playback interface, or a separately designed browser mode.

Likewise, a TMDB/AniList identifier supplies metadata identity, not proof of playback availability or streaming rights. No paid/private-channel list or content-rights entitlement is bundled.

## Security model: defense in depth, not “safe because adblock”

### Protections implemented for this source path

- No WebView/iframe, provider JavaScript, HTML rendering, popups, scriptlets or executable source plugins.
- No automatic recursive catalog crawl, poster/logo requests or prefetch of every stream.
- HTTPS on port 443 only. Reject userinfo, fragments, malformed hosts, unsafe schemes, local/private/link-local/multicast/reserved addresses, IPv4-mapped IPv6 and other excluded special-purpose ranges.
- Validate the root, every catalog redirect and every media entry. Reject mixed public/private DNS answers. Pin validated addresses for catalog requests and the engine's initial media fetches; disable environment proxies.
- Limit redirects, bytes, entries, host counts and time. Catalog redirects are validated hop by hop.
- Catalog fetching does not use browser cookies, authorization or custom request headers. Catalog playback uses a separate cookie-free client and discards the ordinary URL form's Cookie, Referer, User-Agent and seed-file settings.
- Catalog media probe/downloader redirects and HTML/embed playback are rejected by the source-specific engine path. Regular URL playback remains separate and has different behavior.
- Recheck media URL/DNS before opening. Persist catalog provenance so imported entries continue using the restricted path when reopened or added to Home.
- Catalog errors omit raw URLs and provider response text. This does not imply all existing player/AI diagnostics redact every URL.

### Boundaries and limitations

**This is not a complete native playback sandbox or a malware/adblocking product.** When libmpv directly handles a manifest it can resolve hostnames and fetch nested playlists, segments, keys or redirects outside the catalog HTTP client. The current importer cannot enforce a blocklist/public-address policy on every one of those native requests. Malicious media can also target decoder bugs; keep runtimes patched and isolate parsers where possible.

A selected stream necessarily discloses network information such as the user's IP to its hosts. An authorized stream can contain ads in the same video/audio stream. Removing or blocking those is a separate problem; no guarantee is made about server-side inserted ads, tracking or content safety.

Imported URLs and metadata are saved in the existing **local `library.json`, without encryption**, including query values. Do not use secret-bearing source links in this initial version or share that file unredacted. Dedicated OS credential-store-backed auth profiles, secret-free catalog IDs and expiry-aware refresh are future work. Storage encryption, cookie isolation, request filtering and content rights are distinct requirements.

Refreshing does not invalidate the user's access rights, renew signed URLs or authenticate to a provider. Source-specific playback authentication and redirect support are intentionally limited in v1. The public-only policy also excludes local NAS/LAN servers until explicit scoped local-network permission is designed.

## uBlock Origin and native filtering

[uBlock Origin](https://github.com/gorhill/uBlock) is a **browser extension**; installing or copying it does not intercept `reqwest`, FFmpeg or libmpv traffic. Its browser request interception, cosmetic filtering and scriptlets depend on browser integration. Its source carries GPLv3-or-later notices; copying/adapting it requires reviewing the applicable distribution obligations.

[Brave's `adblock-rust`](https://github.com/brave/adblock-rust) is a plausible native filter-matching engine and uses [MPL-2.0](https://github.com/brave/adblock-rust/blob/master/LICENSE). It is **not installed by this change**. Its matcher still needs an enforcement layer that sees every relevant request, and list/resource licenses must be checked separately. MPL-covered source/modifications and notices have distribution obligations even when separate application files use another license.

Before advertising built-in tracker/ad blocking:

1. Establish a single network-policy/enforcement boundary for catalog requests **and native nested media requests**, or clearly restrict what each mode can protect.
2. Integrate a maintained matcher with separately reviewed filter-list licensing, authenticated/versioned updates, bounded rule parsing and rollback.
3. Supply correct request URL/origin/resource context; test redirects, CNAME behavior, multiple CDNs and credentials. A broad third-party block rule can break legitimate playback.
4. Provide clear blocked-request diagnostics, per-source exceptions and a visible explanation of what an exception permits. Never globally disable private-network protections to make one source work.
5. Keep content/parser sandboxing and patch management separate. Lists are not an antivirus guarantee.


## Next compatible source types

- Versioned/paginated JSON catalogs with stable entry IDs and explicit folder nodes, depth/item limits, cycle detection and explicit cross-origin policies.
- Authenticated Jellyfin or similar self-hosted media-server adapters with documented APIs and scoped credentials.
- Optional XMLTV programme guides and channel favourites.
- Provider-side search adapters for collections too large to import locally.

These require explicit interfaces. “Any URL contains everything” is not a reliable or secure protocol contract.

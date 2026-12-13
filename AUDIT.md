# Expat Junk remaining audit findings

Updated December 14, 2026. This document tracks outstanding issues and validation
work only; completed changes have been removed.

## Remaining priorities

| Priority | Problem and consequence | Next change |
| --- | --- | --- |
| Medium | The cache is an unbounded JSON map rewritten on each insertion; multiple app instances can overwrite each other's entries. Settings/secrets likewise do not merge concurrent instance edits. | Use per-entry cache files or SQLite/transactional storage with size/LRU eviction. |
| Medium | Translation HTTP calls have no retry/backoff policy, quota progress, or in-flight network cancellation. Discarding a worker's result does not abort an already-sent HTTP request. | Define bounded retries for transient statuses (honoring `Retry-After`), add batch cancellation, and enforce request-size limits. |
| Medium | Simplified and Traditional Chinese are selectable in the language picker, but only `NotoSansJP` and `NotoSansKR` are bundled; non-overlapping SC/TC glyphs render as missing-glyph boxes. | Bundle dedicated Simplified/Traditional Chinese fallback fonts (or subset CJK faces) and add SC/TC shaping assertions. |
| Medium | Projects refer to an absolute source path. Fingerprints warn on changed content, but moved source files still fail to open without a relink dialog. Legacy projects lack translation provenance. | Add an interactive source-relinking prompt and optional relative paths on save; display unknown provenance explicitly for legacy results. |
| Medium | Translations are raster overlays: translated text cannot be searched or selected, and original source text remains underneath. Export is not redaction. | Decide whether to add an accessible/searchable translation text layer and a separate explicit redaction mode. |
| Lower | The app has no interactive PDF password-entry prompt, bookmark navigation, or `UserUnit` != 1 support, and `LazyDocument` lacks a byte-slice image constructor (causing images to be read twice on open). | Extend upstream `junk-libs` and the document UI around password prompts, `UserUnit` scaling, outlines, and `LazyDocument::from_image_bytes`. |

The next substantial investment should be real-document evaluation, manual source
correction, Chinese font coverage, and transactional cache storage. Keep the
existing GUI and shared rendering boundaries.
For translation quality, build a small Japanese/English evaluation corpus covering
forms, labels, tables, vertical text, ambiguity, numbers and names. Compare providers
on reviewed outputs and cost/latency before claiming a quality winner. Supplying
context is useful infrastructure; it is not a substitute for that evaluation.

## Remaining PDF limitations

- Spatial reading order is heuristic for untagged PDFs. Complex tables and mixed
  orientations still need representative fixtures and manual source correction.
- The lazy page cache bounds resident raster/text data, but excludes encoded
  source bytes, transient parser/render allocations, font caches and GPU textures.
  Measure peak memory on large documents before setting broader memory guarantees.

## Outstanding validation

- Exercise live provider requests, graphical interaction and signed release
  bundles. Local provider payload tests do not cover these integrations.

## Remaining dependency maintenance

RustSec flags `paste`, `ttf-parser`, `zbus_names`, `zvariant`, and
`zvariant_derive` as unmaintained. Track their upstream migrations separately;
no patched releases are listed for these maintenance advisories. Avoid blanket
advisory ignores.

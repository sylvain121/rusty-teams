---
status: proposed
date: 2026-11-30
---

# ADR 0025: LanguageTool proofing uses the public service, off by default

## Context

Users want grammar and spelling suggestions in text inputs. No Teams feature provides this in the app, so this is an own feature. It needs a proofing backend. Options were a bundled checker, a self-hosted LanguageTool server, and the public LanguageTool API.

## Decision

Proofing uses `https://api.languagetoolplus.com/v2/check`, with `language=auto` so the service detects the language of what was typed. The setting is off by default and says in Settings that typed text is sent to that service. Passwords, tokens, API keys and meeting passcodes are never registered with the proofreader. Suggestions underline the text and appear in the input's context menu; nothing is rewritten without the user picking a suggestion.

## Consequences

- The public API's free limits apply: 20 requests per minute, 20,000 characters per request. Checks are debounced and globally rate-limited.
- Search fields and other non-secret inputs are checked too, as requested; users who do not want any text sent can leave the setting off.
- A self-hosted endpoint would need the Settings control to become a URL field; the client is otherwise unchanged.

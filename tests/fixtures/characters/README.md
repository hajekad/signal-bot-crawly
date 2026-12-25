# Character regression suite

Run from the repository root:

```sh
cargo test --locked --test characters
cargo test --locked --test characters measured_writing_habits
cargo test --locked --test characters compact_prompt -- --nocapture
```

Add `--offline` if the Cargo dependencies are cached. The suite is also part of CI.
`tests/characters.rs` runs the real Crawly binary in a temporary home. The Signal
and Open WebUI endpoints are test doubles on loopback. The child does not inherit
the operator's environment. No live group, account, model, or profile is used.

## Add a voice

Copy `expressive.voice.json` to a new `*.voice.json` in this directory. The
writing-habits test discovers these files automatically. Use invented text only;
fixtures and failures are visible in source control and CI logs.

- `messages`: at least 15 distinct utterances by one synthetic speaker. Include
  variation: a single unusual greeting shouldn't define the character. The
  harness adds another speaker and another room separately.
- `sketch`: the scripted response to the first `mimic` request. Give it a
  personality and two or more original `in`/`out` examples. A lore key needs to
  occur in at least two independent target messages.
- `repair` (optional): a second response, only when deliberately testing a
  sketch with insufficient usable examples. Unexpected model calls fail the test.
- `expect` and `avoid`: nonempty lists of literal style cues from
  `src/mimic/style.rs`. Choose cues that distinguish this voice from another.
  They are checked in the synthesis request, exported V3 system prompt, and
  the next chat request, not just in a settings confirmation.

`understated.voice.json` also exercises a sketch that tries to reuse source text,
override instructions and inject weak lore. `keeper.json` is a synthetic operator
card for the separate prompt, alias, speaker, lore, quoting and persistence checks.
Keep their dedicated assertions in sync if editing these controls.

## Interpret results

These are deterministic checks of what Crawly builds, accepts and sends. They do
not grade a real model's wit, naturalness or semantic fidelity. For a new failure,
write a synthetic input, script the bad draft and the desired retry, then assert
both the final outgoing message and the relevant model request. The context test
compares UTF-8 message bytes, not tokenizer output or inference time.

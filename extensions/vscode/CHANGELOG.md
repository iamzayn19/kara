# Changelog

## 0.1.2

- Uses Kara 0.1.2: a local model on laptops with 2 and 4 GB of memory, and
  faster answers in longer tasks.

## 0.1.1

- Published as `iamzayn19.kara-agent` ("Kara Agent").
- Uses the Kara diamond mark for the marketplace and activity-bar icons.
- Windows: no console window flashes up for `kara serve` or `kara connect`.
- Up/Down in the chat box recall earlier prompts.
- "Kara: Export Chat as Markdown" (or `/export`) saves the conversation to a
  .md file: your messages, Kara's replies as written, activity as quotes.
- A model download can be cancelled from its progress notification; it resumes next time.
- "Connect to a Kara machine" passes the token to `kara connect` through the
  environment instead of the command line, where other local users could see it.

## 0.1.0

- First version: chat sidebar, streamed agent events, diff previews with
  per-file reject, permission dialogs, model selection, doctor, selection and
  diagnostics context, plan (`/morpheus`) and review (`/oracle`) modes.

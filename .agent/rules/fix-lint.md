---
trigger: always_on
---

Once you are done editing, run the configured lint, format, and test checks for the affected stacks (as defined in `package.json` and `AGENTS.md`, e.g., `npm run verify` for Node/TypeScript and `npm run rust:check && npm run rust:test` for Rust) and fix any issues they raise before finalizing. Only invoke linters and scripts configured in the workspace rather than inventing ad-hoc global linter flags when a tool is not configured.

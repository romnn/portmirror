# Agent guidelines

## Architecture decision records

Before changing an area that a decision governs, read its record in `adr/`.
A change that alters a recorded decision adds a new record that supersedes the old one.

## Changelog

A pull request with a user-facing change adds one bullet under `## Unreleased` in `CHANGELOG.md`: a
bold one-line statement, optionally followed by one short sentence naming the flag.
Lead a breaking change with `**Breaking:**`.
CI, tooling, tests, refactors and dependency bumps get no entry.

## Versioning

The version follows what users see: the command line and what it prints.
A release that keeps both compatible is a patch, and breaking either bumps the minor version.

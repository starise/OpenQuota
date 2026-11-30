# Contributing to OpenQuota

Thanks for helping improve OpenQuota. Bug reports, feature ideas, documentation fixes, and focused
pull requests are welcome.

By participating, you agree to follow the project [Code of Conduct](CODE_OF_CONDUCT.md).

## Project philosophy

OpenQuota aims for clean design, fast performance, and a focused user experience. Its purpose is
simple: make AI coding subscription usage and quota limits easy to understand without interrupting
the user's work.

New features should fit that purpose, follow the existing architecture, and remain useful across the
supported desktop platforms where applicable. Prefer clear, maintainable solutions over unnecessary
abstractions, dependencies, or complexity. Keep changes small and focused; do not over-engineer.

## Before opening an issue

- Search existing issues and pull requests first.
- Use the latest OpenQuota release when reproducing a bug.
- Include your operating system, architecture, OpenQuota version, and affected provider.
- Never post credentials, access tokens, account identifiers, or unreviewed diagnostic logs.

Security vulnerabilities should not be reported in a public issue. Follow
[SECURITY.md](SECURITY.md) instead.

## Development setup

You need Node.js 26 LTS, pnpm 12.23.0, stable Rust, and the
[Tauri 2 prerequisites](https://v2.tauri.app/start/prerequisites/) for your platform.

```sh
pnpm install --frozen-lockfile
pnpm tauri dev
```

Run the complete quality checks before submitting a pull request:

```sh
pnpm verify
```

## Pull requests

- Keep each pull request focused on one change.
- Explain the problem and the chosen solution.
- Add or update tests when behavior changes.
- Include screenshots for visible interface changes.
- Keep platform-specific behavior working on Windows, macOS, and Linux where applicable.
- Do not include unrelated formatting, generated build output, credentials, or local configuration.

## Commit messages

Commit history is validated from the adoption baseline
`bce858c9` onward; earlier commits predate the policy.

- Keep each commit to one logical change. Use Conventional Commits with a
  lowercase type: `build`, `chore`, `ci`, `docs`, `feat`, `fix`, `perf`,
  `refactor`, `revert`, `style`, or `test`. Use a scope when it helps,
  reusing the scopes already in the history.
- Write an English imperative subject, normally starting lowercase and ending
  without a period. Aim for 50 characters after the prefix and cap the
  complete header at 72. Add a body when it adds context and wrap it at 72
  characters, keeping URLs and inseparable identifiers intact.
- A change is breaking when users must change how they call, configure, or
  depend on the project, for example by removing or renaming a public
  option. Mark it with `!` before the colon, a
  `BREAKING CHANGE: <description>` footer, or both. Separate the footer from
  preceding content with a blank line. `BREAKING-CHANGE:` is equivalent.
  Prefer both markers when the footer explains impact or migration.

## Branches and pull requests

Name branches `<type>/<short-description>` in lowercase kebab-case, using
the commit types above, for example `fix/hook-path-detection`. Start each
branch from the up-to-date default branch.

Keep each pull request to one focused change. Independent pull requests
proceed in parallel. A dependent one starts after the one it needs lands.

Squash-merge pull requests. Title each with a commit header that summarizes
the branch, using the type of its most significant change and `!` when any
change is breaking. The title becomes the header of the commit that lands,
so leave room within the cap for a suffix such as ` (#123)`. The description
becomes its body. When integrating locally, run `git merge --squash` and
commit with the same message.

By contributing, you agree that your contribution is licensed under the repository's
[MIT License](LICENSE).

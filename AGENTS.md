## Agent skills

### Issue tracker

For GitHub issues and specs, read [the tracker instructions](docs/agents/issue-tracker.md).

### Triage labels

When applying a triage role, read [the label mapping](docs/agents/triage-labels.md).

### Domain docs

Before design or implementation, read [the domain documentation guide](docs/agents/domain.md).

## Browser tests

Run `pnpm test:e2e` when changing browser interactions such as keyboard navigation, focus, or drag and drop.
If Chromium is missing, install it with `pnpm exec playwright install --only-shell chromium`.

## Commit workflow

When creating branches or drafting and creating commits, follow [the contribution policy](CONTRIBUTING.md) and use the `repo-commit` skill when available.

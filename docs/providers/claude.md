# Claude Code

OpenQuota tracks Claude subscription limits and local Claude usage history.

## What it tracks

| Metric                           | Meaning                                                      |
| -------------------------------- | ------------------------------------------------------------ |
| Session                          | Usage remaining in the current session window                |
| Weekly                           | Usage remaining in the weekly window                         |
| Sonnet / Fable                   | Model-specific limits when they are reported for the account |
| Extra Usage                      | Extra-usage allowance or spending reported by Claude         |
| Rate Limit Resets                | Available limit resets, which can be used from OpenQuota     |
| Today / Yesterday / Last 30 Days | Tokens and estimated spend calculated from local usage logs  |
| Usage Trend                      | Recent local usage over time                                 |

## Sign-in and local data

Sign in with Claude Code by running `claude`. OpenQuota reads the credentials maintained by the
CLI, including `CLAUDE_CONFIG_DIR` when it is set. Claude Code handles credential renewal.

## Rate limit resets

Claude occasionally grants one-off resets that refill your usage limits, also shown as "Reset for
free" in Claude's usage settings. OpenQuota checks for them at most once an hour per account,
because Claude limits how often that check can run. Using a reset from OpenQuota spends it
immediately and can't be undone.

Claude offers resets only to clients it recognizes as a current Claude Code, so OpenQuota
identifies itself with the Claude Code version the login last ran.

## Multiple accounts

OpenQuota discovers separate Claude Code logins that use custom `CLAUDE_CONFIG_DIR` homes and shows
each account as its own card with independent limits, plan, and local usage history. Logins belonging
to the same Claude account are combined automatically.

Account cards can be renamed from Customize or from the dashboard. If a login is removed, its card
is hidden and returns with its previous customization when the login is detected again.

Live subscription limits currently require a Claude Code login. On macOS, OpenQuota can recognize
that Claude Desktop is installed, but it does not reuse Desktop's encrypted session. Run `claude`
and sign in once if Desktop is your only Claude login.

Spend history is calculated locally from Claude usage logs. It can also include compatible Claude
usage recorded by pi and, on macOS, Claude's local agent-mode sessions. These local records are not
uploaded by OpenQuota.

## Troubleshooting

- **Not logged in** — run `claude`, complete sign-in, then refresh OpenQuota.
- **Claude Desktop login found** — sign in once through the Claude Code CLI.
- **Session or token expired** — open Claude Code with the affected profile, sign in if prompted,
  then refresh OpenQuota.
- **No local history** — use Claude Code normally and check whether `CLAUDE_CONFIG_DIR` points to
  the directory containing your Claude data.

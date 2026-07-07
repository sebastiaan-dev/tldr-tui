# tldr-tui

A Rust terminal UI for generating and persisting daily GitHub repository TLDR reports.

Reports are generated from merged GitHub pull requests via the `gh` CLI and
stored locally in a DuckDB database under your platform data directory, for
example `~/.local/share/tldr-tui/tldr-tui.duckdb` on Linux-like systems. PR
files, native TUI diff views, PR discussion, linked issue context, and LLM
reports are fetched lazily and cached per PR.

## Requirements

- Rust toolchain
- GitHub CLI (`gh`) installed and authenticated (`gh auth login`)

## Run

```sh
cargo run
```

## Configuration

On first run the app writes its config into the local DuckDB database under the
platform data directory, for example `~/.local/share/tldr-tui/tldr-tui.duckdb`
on Linux-like systems. If an older `config.json` exists, it is imported into the
DuckDB-backed config on first run.

The file filter is global and configurable:

```json
{
  "repositories": ["duckdb/duckdb"],
  "ignored_file_patterns": ["*.test", "*.test.*", "test/**", "**/test/**"],
  "llm": {
    "provider": "openai-compatible",
    "endpoint": "https://opencode.ai/zen/go/v1/chat/completions",
    "model": "deepseek-v4-pro",
    "api_key_env": "OPENCODE_GO_API_KEY"
  }
}
```

Filtered files are hidden from file navigation and are excluded from the diff
panel's selected-file workflow.

The PR overview emphasizes review-relevant signals over labels. When cached PR
extras are available, each PR shows total additions/deletions, file count, and
known PR/issue comment count. Unknown values are shown as `?` until that PR's
extras have been fetched.

## Controls

- `g` generate and persist the report for the selected repository/date, then
  incrementally hydrate each PR with files, diff, discussion, and linked issue
  context
- `Shift-L` generate a per-PR LLM impact report using the configured provider
- `Tab` / `Shift-Tab` switch PR detail panel: summary, files, diff,
  discussion, issue, LLM
- `↑`/`↓` select PR, even when the PR list is hidden
- `Enter` or `o` show/hide the PR list, keeping the selected PR active
- `p` show/hide the repository panel
- `[`/`]` select repository, even when the repository panel is hidden
- `d` open the date picker/calendar
  - arrows or `h`/`j`/`k`/`l` move the selected date
  - `PgUp`/`PgDn` change month
  - type `YYYY-MM-DD` to enter a date manually
  - generated/read reports are marked with `●`
- `f` cycle the focused panel
- `j`/`k` scroll or navigate the focused panel
- `n`/`N` jump to next/previous comment in discussion/issue tabs, or
  next/previous changed file elsewhere
- `c` collapse/expand the selected comment
- `a` add a repository (`owner/name` or a `https://github.com/owner/name` URL)
- `r` remove the selected repository
- `q` quit

When both the repository and PR panels are hidden, deep review mode shows the
current context tab and the selected-file diff side by side.

The default configured repository is `duckdb/duckdb`.

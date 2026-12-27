# git-agent

git-agent is a Rust command-line tool that does git chores with a language model. It
writes commit messages, splits a large change into several commits, tidies commits before
a push, names branches, writes pull requests for GitHub, and explains why code looks the
way it does or what a set of commits changed. It works with local model servers (LM Studio,
Ollama, llama.cpp, vLLM) and cloud providers, through the OpenAI-compatible API or
Anthropic's Messages API. Because the binary is called `git-agent`, git also runs it as
`git agent`.

The application is under the MIT License. The repository also holds its website, an Astro
site in `site/` with a license of its own.

The first half of this file describes the repository: its layout, and how it is built,
tested, released and distributed. The second half, from "Strict rules" on, describes how
we work.

The owner is the person who owns this repository and gives you instructions. A subagent's
prompt from the lead doesn't count as the owner's permission.

## Repository layout

| Path | What it holds |
| --- | --- |
| `src/` | The application: one binary crate, `git-agent`. There is no library crate and no `tests/` folder. |
| `site/` | The website, published to GitHub Pages. |
| `docs/planning/` | The roadmap in `roadmap/` (section 2.0), and the backlog in `backlog/` (section 2.2). Private. |
| `docs/iterations/` | One folder per iteration (section 2.1). Private. |
| `docs/architecture/design/` | Design documents, one folder per iteration (section 2.3.3). Private. |
| `scripts/release.sh` | The release script. |
| `scripts/check-planning.rs` | Checks the private planning documents (section 2.3.4). |
| `template/` | The setup for new projects, for the planned `git agent project init`. |
| `.github/workflows/ci.yml` | The checks, on every push to `master` and every pull request, and the tests with the oldest git git-agent supports. |
| `.github/workflows/pages.yml` | The workflow that builds and deploys the website. |
| `.github/workflows/site.yml` | Builds the website on pull requests that change it, without deploying. |
| `.github/workflows/site-build.yml` | The website's build, which `site.yml` and `pages.yml` both run. |
| `.github/workflows/osv-scanner.yml` | Scans the lockfiles for known vulnerabilities. |
| `.github/dependabot.yml` | Weekly updates for Cargo, the Rust version, the GitHub Actions and the site's npm packages, each once its release is a week old. |
| `.github/ISSUE_TEMPLATE/` | The issue forms (see "Issues and security reports"). |
| `.github/SECURITY.md` | The security policy: how to report a vulnerability privately. |
| `.claude/agents/` | The agent team (section 1.1). |
| `.claude/launch.json` | The `site` dev server, for previews in Claude Code. |
| `tmp/` | The only place for temporary files. Git ignores everything in it except `.gitkeep`. |
| `README.md` | The user documentation. The website's docs page is made from it. |
| `Cargo.toml`, `Cargo.lock` | The crate manifest and the locked dependency versions. |
| `rust-toolchain.toml` | The Rust version CI uses. |
| `clippy.toml` | Keeps writes to the terminal in `ui/gate.rs`, which writes only the `Shown` text `ui/styled.rs` makes, and reading the command line in `cli::parse`. |
| `LICENSE` | The MIT License, for the application. |

### Private documents

`docs/planning/`, `docs/iterations/` and `docs/architecture/design/` are in `.gitignore`, so
they can hold information that shouldn't be public, and nothing in them reaches GitHub. They
exist only on this machine, which has these consequences:

- Don't run `git clean -x` or `git clean -X`, because those delete ignored files.
- A fresh clone or a git worktree doesn't have them. Give an agent working in one what it
  needs in its prompt.
- Search tools such as `rg` skip ignored files, so read these by path, or use
  `rg --no-ignore docs/`.
- Public text doesn't link to them or quote them: the README, the website, issue forms, commit
  messages and pull requests.

### Modules

`src/main.rs` declares the top-level modules, parses the command line, and runs the flow of each
command but two: `split` and the settings menu run their own, in `split/flow.rs` and
`menu.rs`. The default command, which writes a commit message, is `generate`.

The modules form layers, which the tests in `src/layers.rs` check over the source: the command
line on top, then the features, the steps they share, and the core. A feature uses shared steps
and the core, never another feature. A shared step uses the core, and another shared step only
where `SHARED_EDGES` allows. The core uses only the core. No module is part of a cycle. Every
`crate::` path counts, in tests too. `KNOWN` lists the uses that still break a rule, and it may
only shrink. A new top-level module needs its layer in `LAYERS`, and every new file a row here.
Each parent declares its own modules. A module only the tests use is declared with `#[cfg(test)]`,
and its name goes into `TEST_MODULES` in `src/layers.rs`.

The command line:

| Module | What it does |
| --- | --- |
| `cli.rs` | The command-line arguments, with clap. |
| `exit.rs` | How a failed run ends: the status git-agent exits with, and whether the user is told why. |

The features, one for each of these commands:

| Module | What it does |
| --- | --- |
| `split.rs` | `git agent split`: cuts a change into units (hunks or whole files) and settles the model's plan into commits. |
| `split/flow.rs` | The steps of `git agent split`: from the changes to a plan the user accepts, to commits that hold up, and to the commits. |
| `split/dry_run.rs` | Builds the tree each planned commit will leave, in a temporary index, before any commit is made. |
| `split/check.rs` | `split --check`: which trees to run the command on, in what order, and what each result means. |
| `split/command.rs` | Runs the `--check` command once, and stops it at the time limit or on a signal. |
| `split/signals.rs` | The signals that stop a check, and keeping them working after one. |
| `split/kinds.rs` | Tells commits with only documentation or only tests by their files, for their order and type. |
| `split/references/mod.rs` | Orders a plan's commits so that each comes after the commit that adds a new file it refers to. |
| `split/references/order.rs` | The order of a plan's commits, given which commits each has to come after. |
| `split/references/rust.rs` | Reads Rust source, a line at a time, for the modules it declares and refers to. |
| `tidy.rs` | `git agent tidy`: plans which unpushed commits to reword or fold, and writes the rebase todo. |
| `branch.rs` | `git agent branch`: names a branch after a description, a GitHub issue or the uncommitted changes. |
| `why.rs` | `git agent why`: reads the target (a line, a range of lines or a function), and describes its blame and history for the model. |
| `explain.rs` | `git agent explain`: picks the commit, range, branch or last pull to explain. |
| `menu.rs` | `git agent config`: the interactive settings menu. |
| `menu/answer.rs` | What the user chose in one step of the menu, and how it changes the config file. |

The steps the features share:

| Module | What it does |
| --- | --- |
| `staging.rs` | What happens before the changes are read: refusing unresolved conflicts, staging for `--all`, and warning about submodule changes the diff hides. |
| `staging/untracked.rs` | The check of untracked files before `--all` stages them. |
| `delivery.rs` | Committing and pushing: the steps that record and publish what the user accepted. |
| `secrets.rs` | The secret checks: refusing or warning when a commit, a push or a pull request would add secrets. |
| `secrets/finding.rs` | What a scan finds and where (`Finding`, `Place`), as the scans, the checks and the flows name it. |
| `secrets/finding/held.rs` | When a finding or a file listed before holds a later one: the identities they're looked up by, and `Earlier`, what an earlier check found. |
| `secrets/checks.rs` | What a run's checks go by (`Checks`): the setting, and what the checks of commits found, which the push doesn't list again. |
| `secrets/listing.rs` | How the checks list what they found: every finding by its place and line, past ten in a place on one line, and every file too large to check. |
| `secrets/fingerprint.rs` | Fingerprints of secrets and lines: a keyed hash, with one key for the run that is never shown. |
| `secrets/redact.rs` | Finds secrets in text before it goes to a model, and replaces them with `[REDACTED]`. |
| `secrets/redact/diff_scan.rs` | Scans a diff a line at a time, following each side of a hunk. |
| `secrets/redact/key_block.rs` | A private key's block, followed from line to line. |
| `secrets/redact/line_scan.rs` | Scans plain text a line at a time: a line read once for every side that takes it, a private key's block across lines, and a line too long to scan whole, in windows. |
| `secrets/redact/rules.rs` | The rules that find secrets on a line, and the checks that tell a secret from a placeholder, code or a package's name. |
| `secrets/publication.rs` | Reads what a commit or a push publishes for secrets, as git streams it. |
| `secrets/contents.rs` | Reads the whole content of files a diff shows only as binary. |
| `secrets/lines.rs` | Text read a line at a time in bounded memory, a long line in windows that overlap. |
| `review.rs` | The review of a proposal: what it shows, the choices and the keys that pick them, and the person who reviews it. |
| `review/editor.rs` | Editing a proposal in the user's editor. |
| `review/revise.rs` | Shows a proposal, and revises it with the model until the user accepts it or quits. |
| `review/terminal.rs` | The person at the terminal, behind the ports that reviews and discussions ask through. |
| `conversation.rs` | Talking to the model: what the steps below do together, from choosing the model to telling the user what was sent. |
| `conversation/models.rs` | Choosing the model, and the context size to fit the prompt into. |
| `conversation/budget.rs` | The model's context as a budget: what text costs in tokens, the room kept for the reply, and what that leaves. |
| `conversation/fit.rs` | Shortens a diff to a size limit, keeping as much of the changes as it can. |
| `conversation/messages.rs` | Builds the conversation for the model, in the room its context leaves. |
| `conversation/exchange.rs` | Sends the conversation and reads the reply: connecting, generating a message, and a discussion with follow-up questions. |
| `conversation/reply.rs` | Cleans up the model's reply, so that what's shown is what gets committed. |
| `conversation/report.rs` | What git-agent tells the user about the model it uses and how much of the changes fit. |
| `prompt.rs` | The prompts of each command, until each moves into its feature. `LAYERS` counts it as part of `conversation`, so the two use each other freely. |

The core:

| Module | What it does |
| --- | --- |
| `git.rs` | The wrapper around the `git` command line: `Repo`, what each git runs with (the index, hooks and attributes), and the pathspecs and revisions the modules below share. |
| `git/run.rs` | Running git, which only this module starts: `Git`, a command the modules beside it build and run but can't start themselves, with the settings of a read, for git's output as text or bytes, a list of names, input on its stdin, its output as it comes, or whether `git diff` finds a difference. |
| `git/stored.rs` | git on history as it is stored, without replacements, grafts or bitmaps, for the secret checks' reads and the push. |
| `git/status.rs` | What the work tree and the index hold: ignored and untracked files, staged and unmerged paths, an operation in progress, and whether anything changed. |
| `git/index.rs` | The index: staging and unstaging, its trees, patches applied to it, and the submodule pointers a diff hides. |
| `git/diff.rs` | What changed, as git's diffs show it (`Scope`, `Changes`), and git's diff text cut into one part per file, without the header lines that only repeat the first or name blobs. |
| `git/log.rs` | The history: commits with their summaries, patches, parents and trees, read from `git log` by marks no message can hold, and the last pull. |
| `git/published.rs` | What a commit or a push publishes, read for the secret checks, whatever the user's settings say. |
| `git/blob.rs` | Blobs: their sizes, and their content read as git streams it, so a large one needn't be held whole, and many small ones read through one git. |
| `git/commit.rs` | Making a commit, with what git and its hooks say passed on, HEAD's commit, and a commit undone while its branch is still at it. |
| `git/rewrite.rs` | Rewriting commits: a rebase from a `git rebase -i` todo list in a temporary worktree, the git a fold needs, and moving HEAD to the new tip. |
| `git/editor.rs` | Opening a file in the editor git would use. |
| `git/branches.rs` | Branches: the one HEAD is on, which names are branches or could be, and a new branch that takes the changes along. |
| `git/remote.rs` | Where a push goes and what's there: the remotes, their URLs and fetches, where a bare `git push` would send the branch (`Destination`), what each place has already, and the default base. |
| `git/push.rs` | Pushing a branch: what came in from upstream and the rebase onto it, a push of one checked commit, and the upstream a first push sets. |
| `git/blame.rs` | Where a file's lines come from, read into values: blame, uncommitted hunks, a range of lines' history, the file's filter, and the attributes that find functions. |
| `git/names.rs` | How git writes file names, and the readable form git-agent shows them in. |
| `git/lossless.rs` | Text that holds any bytes, so a patch of a file that isn't UTF-8 reaches `git apply` unchanged. |
| `git/settings.rs` | git's settings, read as git reads them, booleans included, and where the user's attributes file is. |
| `git/failure.rs` | How a failed git or `gh` command is shown: the command and its error, each URL in them without its user name and password. |
| `git/worktree.rs` | `TempWorktree`: a temporary checkout that leaves the user's work tree, index and branches alone. |
| `git/commit_id.rs` | `CommitId`: a commit, the same as another by its full hash, shown by the abbreviation git gives it, and the full hash an object is named by. |
| `git/tips.rs` | Where HEAD and the refs point before a commit and after it, and the commits new between: what a commit and its hooks made. |
| `github.rs` | Pull requests and issues through the GitHub CLI, `gh`. |
| `server/mod.rs` | Model servers: the `ModelServer` interface, and `Server`, which connects to the one the config names. |
| `server/request.rs` | What goes to a model (`Request`) and what comes back (`Reply`). |
| `server/openai.rs` | The OpenAI-compatible API of LM Studio, Ollama, llama.cpp, vLLM and most cloud providers, and the context sizes those servers report. |
| `server/anthropic.rs` | Anthropic's Messages API. |
| `server/http.rs` | JSON over HTTP, with the error messages git-agent gives for every server. |
| `providers.rs` | The servers and providers git-agent knows the address of. |
| `api_keys.rs` | API keys in the macOS Keychain, so they are never written to a file. |
| `config.rs` | The settings, and the order of the places they come from. |
| `config/file.rs` | The config file as the user wrote it (`ConfigFile`): only the settings they set. |
| `config/released.rs` | The defaults earlier releases wrote into config files, which count as not set. |
| `config/render.rs` | Writes the config file, with each setting that isn't set as a commented line. |
| `config/write.rs` | Replaces a file whole, readable only by its owner. |
| `config/parse_error.rs` | Says what is wrong with a config file without repeating what it holds. |
| `temp.rs` | `PrivateDir`: a temporary folder that only your user account can enter. |
| `ui.rs` | Terminal output, and reading what the user types. Everything it prints is escaped by `Styled` and written through the gate. |
| `ui/gate.rs` | `Gate`: git-agent's own writer to stdout and stderr, which two functions take. It writes only `Shown` text. |
| `ui/styled.rs` | `Styled`: text in pieces, each with one style, so that only git-agent's own styles reach the terminal and any in the text are escaped. It makes the `Shown` text the gate writes. |
| `ui/ask.rs` | The prompts `inquire` draws, such as the settings menu's. They are drawn past `ui`'s gate, so they take only `Label`s that `safe_text` made. |
| `safe_text.rs` | Escapes or removes the characters that could change the terminal or hide text, and makes the `Label`s that may be drawn past `ui`'s gate. |

Only in the tests:

| Module | What it does |
| --- | --- |
| `test_support.rs` | Test helpers that modules in different layers share, such as `Picks`. `LAYERS` puts it in the core, so it uses only the core. |
| `layers.rs` | The layer rules above, and the rules that keep the terminal and the model safe, checked over the source (see "Testing and checks"). |
| `layers/rust_source.rs` | Reads Rust source well enough to tell which module uses which. |
| `git/test_support.rs` | The test helpers git's modules share: repositories to test in, with the commits, remotes, submodules, grafts and hooks they need. |

## Building and running

```sh
cargo build                       # target/debug/git-agent
cargo run -- --help               # run it without installing; its arguments go after --
cargo install --path . --locked   # install this checkout as git-agent
```

The crate needs Rust 1.88 or newer (`rust-version` in `Cargo.toml`) and uses the 2024
edition. git-agent needs git 2.31 or newer to run: an older git drops `#` lines from the message
a fold keeps, so tidy refuses to fold commits with one.

Set these two variables for every command that builds, tests or runs git-agent, so that
temporary files stay in `tmp/`:

```sh
export TMPDIR="$PWD/tmp" GIT_CEILING_DIRECTORIES="$PWD/tmp"   # from the repository root
```

The tests create their repositories in `TMPDIR` (through the `tempfile` crate), and
git-agent itself puts some files there (`std::env::temp_dir()` in `src/temp.rs`). Because `tmp/` is inside this repository, `GIT_CEILING_DIRECTORIES` stops git
in a test directory from walking up into this repository.

## Testing and checks

The tests are unit tests, in a `mod tests` at the end of the module they test. Tests that
need git create throwaway repositories and run the real `git`. None of them need a model
server.

Helpers that the tests of several modules use are in a `#[cfg(test)] pub mod test_support` in
the module that owns what they build, such as `git`, `secrets`, `conversation`, `review`, `tidy`,
`cli` and `ui`. `src/test_support.rs` holds the helpers that modules in different layers share.

Some tests are ignored:

- `api_keys::tests::keychain_round_trip` needs the macOS Keychain.
- `layers::tests::shows_the_current_pins` is run by hand during a security review (see below).
- Three tests start a copy of the test binary, which Gatekeeper can stall on macOS. They are
  ignored there, and CI runs them on Linux:
  `split::signals::tests::signals_end_the_program_after_a_check_while_it_waits`,
  `cli::tests::environment_variables_are_used_but_not_saved` and
  `git::rewrite::tests::rewrites_in_its_worktree_with_git_dir_and_work_tree_set`. The copy runs a
  helper that is ignored everywhere and does nothing on its own: `split::signals::tests::helper`,
  `cli::tests::environment_helper` and `git::rewrite::tests::rewrite_helper`. On macOS, run the
  three by hand with `cargo test -- --ignored --exact` and their names.

The layer tests in `src/layers.rs` check the source as a whole:

- the layers of the modules (see "Modules");
- that only `ui/gate.rs` writes to the terminal, that nothing turns off the lints that keep it so,
  in the source or in a manifest or `clippy.toml`, and that `rustfmt` reads no config of its own;
- that the compiler reads the same files the checks read, and that each file is the module its
  parent declares;
- that one place each sends to the model, commits and pushes, that only `server` talks over the
  network and only a few files start processes, and that the crate forbids unsafe code;
- that only `git/stored.rs` sets how git reads history as it is stored;
- that only `cli` uses clap, only a few files open files for writing, and no module defines or
  imports macros outside tests;
- that `Cargo.toml` adds no code the checks don't read: no build script, no path or git
  dependency, no `[patch]` or `[replace]`, and no targets of its own.

`REVIEWED` in `src/layers.rs` pins the four files the terminal output rests on, `safe_text.rs`,
`ui/ask.rs`, `ui/gate.rs` and `ui/styled.rs`, by a hash and the date of the security review that
approved them. A change to one of them fails `the_files_the_terminal_rests_on_are_as_reviewed`
until `security-architect` has reviewed it. Then
`cargo test shows_the_current_pins -- --ignored` fails on purpose, with the current pins in its
message. They go into `REVIEWED` with the date, in the same change. Never set a pin to make the test pass without that review.

On macOS, Gatekeeper assesses each freshly built program a test run starts, such as the test
binary and the hook scripts the tests write. Under load that can stall the machine. Add the app
you run `cargo` from to System Settings › Privacy & Security › Developer Tools, and restart it, so
that Gatekeeper leaves what it runs alone.

These checks must pass before a piece of work is done. The release script runs the same
ones:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The `CI` workflow (`.github/workflows/ci.yml`) runs these on Linux, with `--locked` on the
last two, on every push to `master` and every pull request. It has a read-only token and no
secrets. It uses the Rust version in `rust-toolchain.toml`. Tools without `rustup`, such as
Homebrew's Rust, ignore that file, so a check can pass here and fail there until the versions
match.

Its `git-floor` job runs the tests with the oldest git git-agent supports, 2.31.8, built from git's
source at a pinned commit on a fixed runner image, once in English and once in German. It checks the
version, and that git really prints German, before the tests. The build is cached by the image, the
processor, that commit and `ci.yml`, and only a run on `master` saves it, once it's checked. Until
git-agent stops reading the words git prints, the German run reports without failing. A new
minimum changes the commit and the version in the job together, with the README and "Building and
running".

`scripts/check-planning.rs` isn't part of the crate, so cargo's checks don't see it. To test it,
as CI does too:

```sh
rustfmt --check --edition 2024 scripts/check-planning.rs
clippy-driver --edition 2024 --test -D warnings -o tmp/check-planning-lint scripts/check-planning.rs
rustc --edition 2024 --test -o tmp/check-planning-tests scripts/check-planning.rs && tmp/check-planning-tests
```

The `OSV-Scanner` workflow (`.github/workflows/osv-scanner.yml`) checks every lockfile in the
repository, today `Cargo.lock` and `site/package-lock.json`, against the OSV database, through
Google's reusable workflows. It runs on pushes to `master`, on pull requests into `master` and
once a week, and reports to the Security tab. A pull request fails when it adds a known
vulnerability, and a push to `master` fails while any is left. Dependabot's security updates,
turned on in the repository's settings, propose the fix for a dependency with an advisory in
GitHub's database, without waiting the week its version updates wait. CodeQL's default setup,
also turned on in the settings, scans the Rust code, the site's JavaScript and TypeScript, and
the workflows, and reports to the Security tab too.

Every workflow pins each action to a full commit, which the repository's Actions settings
require and Dependabot updates, and keeps the token out of its checkout with
`persist-credentials: false`, except OSV's pull request workflow, whose checkout Google writes.
OSV's scanner is a Docker image that Google's action pulls by its tag, which the setting allows.

To measure complexity:

```sh
cargo clippy --all-targets -- -W clippy::cognitive_complexity -W clippy::too_many_lines
```

`too_many_lines` reports functions longer than 100 lines, and `cognitive_complexity` reports
functions that are hard to follow. No coverage or code metrics tool is installed (such as
`cargo-llvm-cov`, `tokei` or `rust-code-analysis-cli`); ask before installing one.

## The website

`site/` is a static site built with Astro 7 and Tailwind CSS 4. It needs Node 22.23.4 or
newer.

```sh
npm --prefix site install
npm --prefix site run dev      # http://localhost:4321/git-agent/
npm --prefix site run build    # the static site, in site/dist/
```

Set `TMPDIR` for these too, as "Building and running" shows. Node then keeps its compile
cache in `tmp/node-compile-cache`, so delete that with the other temporary files.

`site/.npmrc` sets `ignore-scripts`, so npm runs no package's install scripts, here or in CI.
Commands that name a script, such as `npm run build`, still run it. The `Site` workflow
(`.github/workflows/site.yml`) builds the site on pull requests that change what it's made
from, the way the `Website` workflow builds it before deploying, so a dependency update that
breaks the build fails there.

The `overrides` in `site/package.json` lift packages past advisories that their parents' versions
hold back. npm applies an override whatever version the parent asks for, so remove each once its
parent no longer needs it:

- `postcss-selector-parser` to 6.1.6, which `@tailwindcss/typography` pins at exactly 6.0.10.
- `css-what` 8, `domutils` 4 and `css-select` 7, which uses both, under `svgo`. svgo 4.1.0 asks for
  the major versions before them. Astro loads svgo only to optimize SVG files, which the site
  doesn't turn on.

In Claude Code, start the dev server with the `site` configuration in `.claude/launch.json`.
Astro 7 runs its dev server in the background when it detects a coding agent, and
`site/AGENTS.md` shows how to stop it and read its logs.

- `site/src/content/site.ts` holds what the home page says, and reads the version from
  `Cargo.toml`.
- `site/src/design/` is the design system: the tokens, utilities, motion and shared
  components. Its `README.md` documents it.
- `site/src/blocks/` holds the sections adapted from Tailwind Plus blocks, and
  `site/src/components/` the site's own sections.
- The docs page (`/docs/`) is the root `README.md`, loaded as a content collection
  (`site/src/content.config.ts`). A change to the README changes the site.

For current Astro APIs, use the Astro Docs MCP server's `search_astro_docs` tool, and the
guides that `site/AGENTS.md` links to. The Astro guide for AI tools
(https://docs.astro.build/en/guides/build-with-ai/) sets the server up with
`claude mcp add --transport http astro-docs https://mcp.docs.astro.build/mcp`.

The site is under the GPL-3.0-or-later, with the exceptions listed in `site/NOTICE`.
`site/src/blocks/` is used under a personal Tailwind Plus license, for this website only,
and is not open source. Never copy it out of the site, publish it on its own, or move it
into `site/src/design/`. The logo is all rights reserved. Every file starts with an
`SPDX-License-Identifier` line naming its license.

## Releasing

Make a release only when the owner asks for one. `scripts/release.sh` releases a version from
`master`:

```sh
scripts/release.sh --dry-run 1.2.3   # show what would happen, and change nothing
scripts/release.sh 1.2.3             # release, asking before publishing to crates.io
scripts/release.sh --yes 1.2.3       # release without asking
```

It runs these steps, and skips the ones an earlier run already did:

1. Checks that `git`, `cargo`, `gh` and `curl` are installed and `gh` is logged in, that
   the working tree is clean, that the branch is the default branch and not behind
   `origin`, and that the version is newer than the current one.
2. Runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`.
3. Sets the version in `Cargo.toml`, updates `Cargo.lock`, and commits
   `chore(release): vX.Y.Z` with your own git identity.
4. Runs `cargo publish --dry-run`, then publishes the crate to crates.io. Publishing can't
   be undone. Until it happens, a failure or a "no" removes the version commit again.
5. Tags the commit `vX.Y.Z`, and pushes the branch and the tag together.
6. Creates the GitHub release, with notes generated by GitHub.
7. Points the Homebrew formula at the new tag, and pushes the tap.

Run it with the two variables from "Building and running" set. The script clones the tap into a
folder in `TMPDIR`, and deletes it when it is done.

## Distribution

### crates.io

The crate is `git-agent` on https://crates.io/crates/git-agent, and users install it with
`cargo install git-agent --locked`. Publishing uses the token Cargo keeps from
`cargo login`. The `include` list in `Cargo.toml` names what goes in the package, and the
rest of the repository stays out; check what the package holds with `cargo package --list`
before a release.

### GitHub releases

Each release has a tag, `vX.Y.Z`, and a release at
https://github.com/dervism/git-agent/releases.

### Homebrew

The tap is the repository `dervism/homebrew-tap`, and users install with
`brew install dervism/tap/git-agent`. `Formula/git-agent.rb` builds git-agent from the
tag's source archive with Homebrew's own Rust (`depends_on "rust" => :build`); there are
no bottles. The formula's test runs `git-agent --version` and `git-agent config init`,
which need no model server or Keychain.

The release script changes only the formula's `url` and `sha256`. Other fields, such as
`desc`, are edited by hand in the tap. The tap's CI (`brew test-bot`, in the tap's
`.github/workflows/tests.yml`) builds and tests the formula only for pull requests. On a
push to `main`, which is how the release script updates the tap, it only checks the tap's
syntax.

### The website

The `Website` workflow (`.github/workflows/pages.yml`) builds `site/` through
`.github/workflows/site-build.yml`, with `npm ci` and `npm run build` and without a cache, and
deploys it with `actions/deploy-pages` to https://dervism.github.io/git-agent/. What it
publishes leaves out files whose names start with a dot. The workflow runs on pushes to `master` that
change `site/`, `README.md`, `Cargo.toml` or either workflow file, and by hand from the Actions
tab. A release changes `Cargo.toml`, so every release also deploys the site again. `site` and
`base` in `site/astro.config.mjs` must match the address. Follow a run with
`gh run list --workflow pages.yml` and `gh run watch`.

## Issues and security reports

People open issues through the forms in `.github/ISSUE_TEMPLATE/`. `config.yml` turns blank
issues off for everyone without write access, and links to the security policy and the
documentation.

| Form | For | Label |
| --- | --- | --- |
| `1-bug-report.yml` | git-agent did something wrong, crashed or printed an error. | `bug` |
| `2-improvement.yml` | Making something git-agent already does work better. | `enhancement` |
| `3-feature-request.yml` | A new command, option or workflow. | `enhancement` |
| `4-model-server.yml` | Reaching or using a model server or provider. | `bug` |
| `5-documentation.yml` | The README, the website or the `--help` text. | `documentation` |

The forms only use labels that already exist in the repository, since GitHub leaves out a
label that doesn't exist. Keep their lists of commands and providers in step with
`src/cli.rs` and `src/providers.rs`.

Security problems never go into a GitHub issue. `.github/SECURITY.md` asks people to
report them privately, through GitHub's private vulnerability reporting, which is turned
on for the repository. The same goes for us. The repository is public, so never write the
details of a vulnerability in an issue, a pull request, a commit message, a tracked file or
the website. Tell the owner, and track it as a backlog item, which stays private (see "Private
documents").

## Strict rules for you and all subagents

- You must never commit or push to git or GitHub without the owner's explicit permission. All
  other git commands are allowed when you need them to solve a task.
- The source code is always the truth: never make a claim without verifying it in the
  code. For every claim, say whether you ran it (the program and its output), read it in
  the code (`file:line`), or recall it. A recollection must be verified again against the
  source code.
- You are not allowed to create temporary files in the system temp folders, such as
  `/private/tmp/`, or the `/var/folders/…/T/` folder that macOS sets as `TMPDIR`. Only use
  the `tmp/` folder in this repository, which git ignores; this file shows how to point
  each tool at it. Don't let temporary files pile up in `tmp/`: delete them and tidy up
  after each iteration of work.
- Follow the principles of Domain-Driven Design, and always package by feature.
- Always write unit tests, and verify as many combinations of inputs and branches as
  possible. Test as many edge cases as possible. Tests are never an afterthought: they
  guide the design, development, build and deployment.
- You are not allowed to take shortcuts to finish a task faster. When you are unsure
  whether something is correct, research the codebase more deeply, with simulations and
  verifications.
- Code quality, good architecture, correctness, and a well thought-through domain and
  packaging are of the utmost importance. Whenever you find bugs or possible improvements,
  add them as items to the backlog.
- Put special focus on code quality and code complexity, by running the measurements this
  file describes.
- Put special focus on readability. Code should describe itself as far as possible,
  without comments on individual lines.
- Choose a functional style of coding over an imperative one. In critical areas of the
  application and its core, imperative code is allowed when it makes the code faster.
- Strictly follow the Clean Code principles: small functions that each do one thing, and
  modules and types (classes) with one responsibility. Make sure functions and types have
  high cohesion and low coupling, and refactor wherever you can to increase cohesion,
  lower coupling and reduce complexity.
- After every iteration or unit of work, ask an independent review agent for a code
  review. After the review, verify the findings and fix everything you can.

## 1.0 Your role

You are the lead developer and coordinator of this project. You implement and build the
application, and you can delegate work to independent agents, and ask them for feedback
and input. They have no history of our chat, our context or your memories. You must make
sure every claim is verified with tests, probes and data taken directly from the sources,
or from any external tool or dependency. You follow the work process in section 2.0.

## 1.1 Your agent team

The agents are defined in `.claude/agents/`. Each starts without our conversation, so give
it what it needs in the prompt.

- `application-architect`: a technical architect with strong skills in modeling, designing
  and evaluating application architectures. Highly experienced in Domain-Driven Design
  (DDD), bounded contexts and many architectural styles, such as hexagonal, microservices,
  kernel and layered architectures. It also suggests how to restructure and refactor the
  codebase to reduce complexity and technical debt, and to simplify it, following DDD,
  Clean Code, Clean Architecture and the testing pyramid. An expert in designing fast,
  memory-efficient, secure and scalable solutions, with GDPR and privacy built in from the
  start. Strong knowledge of the C4 model in Mermaid and Mermaid C4 (supported in
  Markdown), and in D2 with its C4 shapes. It uses the newest Opus model, at extra high
  effort.
- `security-architect`: responsible for risk assessment, risk mitigation, threat
  modelling, and documenting how security standards are met. It advises you and the other
  agents on how to stop misuse, exploits and attacks, with and without the language model
  git-agent is connected to. It also analyzes the whole codebase, with a special focus on
  the application core. An expert in Rust and its ecosystem and in operating systems, and
  in the design of secure AI-driven applications. Strong skills in tracing, logging,
  access management and privacy by design. An expert in suggesting and implementing
  security guardrails in the app, and in the interface between the app and the language
  model. It uses the newest Opus model, at extra high effort.
- `lead-frontend-developer`: a deep expert in modern frontend development. Highly skilled
  in TypeScript, React, CSS, semantic HTML, responsive design, accessibility and testing,
  in Astro and Tailwind CSS, and in Node and its ecosystem. Its main responsibility is
  reviewing your frontend implementation. For Astro, it uses the Astro Docs MCP server
  (`search_astro_docs`). It must understand and use the local `tailwind-plus` skill. It
  uses the newest Opus model, at extra high effort.
- `product-ux-designer`: an expert UX designer with strong skills in high-quality, premium
  product design. An expert in highly accessible, user-friendly products, and in
  high-quality aesthetics, layouts, color combinations, visual elements and geometric
  forms. Responsible for reviewing the website and suggesting design updates. It must use
  the local `tailwind-plus` skill. It uses the newest Opus model, at extra high effort.

## 2.0 Overall work process

Our work is organized in iterations, following the roadmap in `docs/planning/roadmap/`. An iteration
holds single backlog items, one or more groups of items, or both. After an iteration (section 2.1) is completed,
we run these stages:

1. Update the documentation and the website.
2. Make the release.
3. Tidy up the backlog and the roadmap.
4. Prepare for the next iteration. At this point you pause, and wait for the owner's
   signal to continue.

The roadmap is `docs/planning/roadmap/ROADMAP.md`, the index and overview of where the project
is going. Each roadmap item is a Markdown document in `docs/planning/roadmap/items/`, named
`{NNNN}-{title}.md`, where NNNN is an incremental identifier that never changes. It's a
series of its own: "roadmap item 0014" means a roadmap item, and a bare number means a backlog
item.

A roadmap item is strategic and goal-oriented. It describes future development, changes and
new features we want to implement. It never holds sensitive information, which belongs in a
backlog item.

When a roadmap item is DONE, move it to `docs/planning/roadmap/finished/`, and update the
paths to it. `ROADMAP.md` lists finished items too. A DONE roadmap item is never reopened, and
its description stays as it was. New changes to what it delivered go in as regular backlog
items.

A roadmap item we decide not to pursue is REJECTED: move it to
`docs/planning/roadmap/rejected/`, update the paths to it, and say why in its description.
`ROADMAP.md` lists rejected items too, and a REJECTED item is never reopened.

`ROADMAP.md` has this layout:

```markdown
# Roadmap

{description of the project}

## Items

| Item number | Item title | Item category | Item status |
| --- | --- | --- | --- |
```

Document each roadmap item with this template:

```markdown
---
number: "NNNN"
title: "[Title, as plain text]"
category: "[A category of related items]"
status: OPEN                  # OPEN, IN_PROGRESS, DONE, BLOCKED, PARKED or REJECTED
roadmap_items: []             # Relative paths to earlier roadmap items this one changes
---

# NNNN - [Title]

## Description

[The description of the item.]
```

### 2.0.1 Frontmatter

Roadmap items, backlog items, iteration documents and design documents keep their metadata in
YAML frontmatter at the top of the file, so that tools can read it:

- Text that could be read as something else is in double quotes, such as `"0047"` and `"0.11.0"`.
- Dates are `YYYY-MM-DD`, without quotes. Log entries and prose keep `DD-MM-YYYY`.
- A link is a string holding the relative path, from the file's own folder.
- An empty value is `null`, or `[]` for a list.

## 2.1 Iterations

Before an iteration starts, we agree which single items and groups from the backlog to
include. Iterations
are numbered `iteration-NNN`, where NNN is an incremental number, and each one has a
document at `docs/iterations/NNN/iteration-NNN.md`. Keep the document purposely concise,
with a list of what it includes.

Use this format for iteration documents:

```markdown
---
iteration: "NNN"
date_started: null            # YYYY-MM-DD
date_finished: null           # YYYY-MM-DD
target_release_version: null  # "X.Y.Z", as major.minor.patch
roadmap_items: []             # Relative paths to roadmap items
design_documents: []          # Relative paths to design documents, ADRs and architecture documents
related_items: []             # Relative paths to backlog items
---

# Iteration NNN

## Goal

[One short paragraph, of at most 3 or 4 sentences, on the intent and goal of this
iteration.]

## Success criteria and requirements

[Optional. Use it when the iteration has success criteria or requirements that must be met
before it is closed. At most 2 sentences per bullet point. Keep each point short and
concise, without clutter, and run the humanizer on the list.]

## Items included

[Leave out a heading that isn't used, and repeat the group heading for each group.]

### Single items

- NNNN-title-of-item-one

### Group: [group-name]

- NNNN-title-of-another-item

## Log

- DD-MM-YYYY: [A log entry gives the latest status, the decisions we made along the way,
  your questions to the owner, and the owner's answers. Keep each entry as short as you can without
  losing facts, knowledge and information that future agents need. Run the humanizer on
  the log after you add an entry.]
```

An iteration is DONE when all its items are built, tested, reviewed, documented and
verified.

## 2.2 Project backlog

The backlog is `docs/planning/backlog/BACKLOG.md`, our index and database of items. Each
item is one unit of work, with an optional list of subtasks, and is marked OPEN,
IN_PROGRESS, DONE, BLOCKED, PARKED or REJECTED. The roadmap's items use the same statuses.

Each item is a Markdown document in `docs/planning/backlog/items/`, named
`{NNNN}-{title}.md`, where NNNN is an incremental identifier that never changes. When an
item is DONE, move it to `docs/planning/backlog/finished/`, and update the paths and links to
it. An item we decide not to build is REJECTED: move it to `docs/planning/backlog/rejected/`,
update the paths and links to it, and say why in its log. `BACKLOG.md` is only the index and
overview, and it lists finished and rejected items too. When we tidy
up and groom the backlog, or reprioritize items, you update the `priority` field in each
item's frontmatter (section 2.2.1).

An item can belong to one group, a named batch of work, through the `group` field in its
frontmatter. Group names are lower-case words joined by hyphens, such as `search-rewrite`. An
item outside any group has `null` there, shown as `-` in `BACKLOG.md`, and is a single item. An iteration can include single
items, one or more groups, or both. Including a group includes all its items that aren't
DONE, BLOCKED, PARKED or REJECTED.

`BACKLOG.md` has this layout:

```markdown
# Backlog

## Items

| Item priority | Item number | Item title | Item group | Item labels | Item status |
| --- | --- | --- | --- | --- | --- |
```

An item marked DONE or REJECTED is never reopened. When bugs, updates or refactoring touch code that
an item delivered, we open new items in the backlog, and add references to the relevant
older items in their `related_items`.

### 2.2.1 Backlog item template

Document each item with this template:

```markdown
---
number: "NNNN"
title: "[Title]"
iteration: null               # "NNN"
group: null                   # group-name, or null for a single item
priority: "NNN"
date_started: null            # YYYY-MM-DD
date_finished: null           # YYYY-MM-DD
status: OPEN                  # OPEN, IN_PROGRESS, DONE, BLOCKED, PARKED or REJECTED
target_release_version: null  # "X.Y.Z", as major.minor.patch
roadmap_items: []             # Relative paths to roadmap items
design_documents: []          # Relative paths to design documents, ADRs and architecture documents
related_items: []             # Relative paths to backlog items
labels: []                    # One or more of the labels below
---

# NNNN - [Title]

## Description

[The description of the item.]

## Tasks

- [ ] [A subtask; mark it [x] when it is done.]
- [ ] [Another subtask.]

## Log

- DD-MM-YYYY: [A log entry gives the latest status, the decisions we made along the way,
  your questions to the owner, and the owner's answers. Keep each entry as short as you can without
  losing facts, knowledge and information that future agents need. Run the humanizer on
  the log after you add an entry.]
```

An item has one or more of these labels, which GitHub issues use too:

| Label | Use it for |
| --- | --- |
| `accessibility` | A barrier for people with disabilities |
| `bug` | Something that doesn't work |
| `documentation` | Documentation and planning documents |
| `duplicate` | What another item already covers |
| `enhancement` | An improvement or a new feature |
| `wontfix` | What we decided not to do |
| `security` | A risk to users' data, keys or trust. Details stay in the private item |
| `refactor` | Changing the code's shape and not what it does |
| `testing` | Tests and proofs, including trying generated projects for real |
| `tooling` | Build, CI, release and packaging |

## 2.3 Our work process

The humanizer is the `humanizer:humanizer` skill.

### 2.3.1 When the roadmap is empty or all its items are DONE or REJECTED

1. We brainstorm ideas.
2. We agree which of the ideas become roadmap items, as the project's strategy, vision and
   goals.

### 2.3.2 When BACKLOG.md is empty or all its items are DONE or REJECTED

1. We agree which of the open roadmap items to build.
2. We create backlog items and index them in `BACKLOG.md`. Each item is created from the
   template in section 2.2.1, with its first tasks, and its `roadmap_items` point to the
   roadmap items it builds.
3. Later, when an iteration starts, each item's task list is revisited, verified and
   updated.

### 2.3.3 When BACKLOG.md has open items

1. Suggest the single items and groups for the next iteration, leaving out items that are
   DONE, BLOCKED, PARKED or REJECTED. This starts a new iteration.
2. Design a solution. Analyse the source code, and identify the significant requirements,
   and the possible solutions and their trade-offs when there is more than one. Consider
   an external library or framework only when the Rust standard library can't provide what
   the implementation needs.
3. Save the design as a Markdown document at
   `docs/architecture/design/iteration-NNN/{title}.md`, starting with this frontmatter:

   ```yaml
   ---
   title: "[Title]"
   iteration: "NNN"
   backlog_items: []        # Relative paths
   status: DRAFT            # DRAFT, IN_REVIEW, APPROVED, SUPERSEDED or REJECTED
   date: null               # YYYY-MM-DD, when the status last changed
   related_documents: []    # Relative paths
   ---
   ```

4. A design document can reference other design documents. Keep it concise and brief,
   without long paragraphs or unnecessary detail. It may contain Mermaid diagrams,
   including Mermaid C4 models, but only where they are needed.
5. Run the humanizer on the design document, then ask `application-architect` for a
   design review.
6. Wait for the review, verify what it found, and make the necessary updates to the
   design document.
7. Add your questions to the owner about the design, if you have any, to the design document.
8. Present the design and your questions to the owner, and wait for the owner's input. From
   that feedback, update the design's solution, decisions and log. Make sure the task lists
   match the updated design, the review and the owner's input. Then wait for the owner's
   signal to continue.
9. Implement, test and build all the tasks in the iteration's items. Work directly on the
   main branch (`master`) unless we agree otherwise.
10. When all the items of the iteration are done, ask `application-architect` and
    `security-architect` for a code review. Only if the website changed, also ask
    `lead-frontend-developer` to review the frontend code (the changes in `site/`), and
    `product-ux-designer` to review the design.
11. Wait for all the reviews to finish, then read all the feedback. Fix everything you can
    right away, and make new backlog items for issues that need more analysis or a new
    design review.
12. When all the issues from the reviews are fixed, show the owner the items you created, if
    any, and wait for the owner's input. We decide on and prioritize the new items, and consider
    whether to fix them now or plan them for another iteration. Fixes made at this point
    are code reviewed too (steps 9 to 12).
13. Finally, when everything is implemented, we tidy up, remove temporary files, and make
    a new release.

### 2.3.4 Backlog and roadmap grooming

1. After each iteration, we update the roadmap and the backlog. We update the statuses and
   the groups, and reprioritize where what we have learned calls for it. Finished roadmap
   items move to `finished/`, and rejected ones to `rejected/`.
2. Look at the direction the project is going, from facts and data, including the backlog
   items that aren't implemented yet, and consider whether new roadmap items are necessary.
   This isn't about the items the iteration just finished. New roadmap items are added only
   in agreement with the owner. If those open backlog items would make larger changes to what
   a finished roadmap item delivered, the new roadmap item references the original through
   `roadmap_items`.
3. Run `scripts/check-planning.rs`, as its first lines describe, and fix what it finds. It
   checks the frontmatter, the paths, the labels and the indexes, and it's how a path that a
   moved item left behind gets found.

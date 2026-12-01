# OWL-21 · Make the ci check required on main once the repository is public

Settles: [build plan](../build-plan.md), "P9 · Open-source readiness", part 10, "The formula on main (OWL-549)"; OWL-8's CI matrix, whose job `ci` becomes required on `main`.

## Why it waited (2026-09-28)

OWL-8 asked for CI to be a required check on `main`. On 2026-09-28 the repository was private on GitHub's free plan, where branch protection and rulesets answer 403 `Upgrade to GitHub Pro or make this repository public to enable this feature.` (the same answer recorded on a private sandbox on 2026-10-24, [build plan](../build-plan.md), C19). The maintainer moved the ticket to P9, after the repository went public.

## Live checks (2026-12-01)

Run by the maintainer's session with the maintainer's `gh` login, on `pitchopp/owlshift`, public.

- No branch protection and no ruleset on `main`.
- A ruleset naming GitHub Actions (integration 15368) as a bypass actor answered 422 `Actor GitHub Actions integration must be part of the ruleset source or owner organization`: on a personal repository the Actions bot, and so the workflow's token, cannot bypass a ruleset.
- A disabled ruleset was accepted (id 28462260): target `~DEFAULT_BRANCH`, rule `required_status_checks` with the context `ci` of integration 15368 and `strict` false, one bypass actor of type `DeployKey`, mode `always`.

So the formula's commit, which went through the contents API with the workflow's token, would be refused once the ruleset is active, and the contents API takes no deploy key.

## As built (2026-12-01)

Decided by the maintainer on 2026-12-01 on OWL-21: the job `commit` of `.github/workflows/formula.yml` pushes over SSH with a deploy key with write access, held as the secret `FORMULA_DEPLOY_KEY` of the environment `formula`, whose deployment rule admits tags `v*` only (a `release: published` run is on the tag's ref).

- `scripts/release/formula-commit.sh VERSION FORMULA REMOTE` fetches main (`--depth 1`) into a bare repository of its own, decides as before (nothing when main's formula is this one or of a newer version), builds the commit with `hash-object`, `read-tree`, `update-index --add --cacheinfo`, `write-tree` and `commit-tree`, so that `Formula/owlshift.rb` is the only change, and pushes `<commit>:refs/heads/main` with no force. A push refused as not a fast-forward (`--porcelain`'s `[rejected]`, main moved) is tried once more after a new fetch and decision; anything else (`[remote rejected]` from a rule or a hook, an SSH failure) fails at once with git's output. Author, committer and sign-off are `github-actions[bot]`. The script runs git alone, with `LC_ALL=C`; the transport is the workflow's.
- The job `commit` has no `contents: write` any more: both jobs' tokens are read-only. One step writes GitHub's SSH host keys from `gh api meta` (`github.com <key>` lines) to a `known_hosts` file; the next starts an `ssh-agent`, adds the key from the environment variable through `ssh-add -`, unsets the variable, and runs the script with `GIT_SSH_COMMAND` set to `-F /dev/null`, `BatchMode`, `ConnectTimeout=30` and `StrictHostKeyChecking=yes` on that file. The key is never written to disk; the agent is killed when the step ends. An empty secret fails the step with a message naming CONTRIBUTING.md.
- A push with a deploy key starts `push` workflows: GitHub's "Events that trigger workflows", `push`, says its run's "pushed by" is the administrator who verified the key; only the workflow's token is documented as starting no run ("Triggering a workflow"). So `ci` runs on the formula's commit once it is on main; it does not gate it.
- Tests: `the_formula_workflow_keeps_its_guards` (the secret and the environment in `commit` alone, no job with `contents: write`, one push in the script, of a single ref with no `+`, and no `gh`, `ssh` or `--force` in it) and `the_formula_is_committed_on_main_once_and_never_backwards`, which runs the script against a bare repository of two commits standing for GitHub, with the machine's git configuration left out: a first commit, of the formula alone and by the bot; the same or an older version, nothing pushed; main moved before the push by a stand-in `git`, one more fetch and push on top of it; moved twice, a failure; a `pre-receive` hook's refusal, a failure after one push.
- Lost: the contents API's commit was made and signed by GitHub, shown Verified; the pushed commit is not signed.
- Known limits. Whoever can push a tag `v*` reaches the key, which is the maintainer alone. The key is not limited to the formula: anything pushed with it passes the ruleset (CONTRIBUTING.md, "A leaked key"). With the ruleset active nobody pushes to main directly, the maintainer included. A race GitHub answers otherwise than as a non-fast-forward (`cannot lock ref`) fails the run, retried with "Re-run failed jobs".

## Activation

Activated on 2026-12-01 at 10:27:42 UTC, once this ticket's pull request (#673) had merged and the deploy key, the environment `formula` (deployment rule: tags `v*`) and its secret `FORMULA_DEPLOY_KEY` were in place. Read right after with `gh api`:

- `repos/pitchopp/owlshift/rulesets/28462260`: name "main requires ci", `enforcement` `active`, target `branch`, `ref_name` including `~DEFAULT_BRANCH`, one bypass actor of type `DeployKey` (`always`), one rule `required_status_checks` with the context `ci` of GitHub Actions (integration 15368), `strict_required_status_checks_policy` false.
- `repos/pitchopp/owlshift/rules/branches/main`: that one rule, from ruleset 28462260.

- Pull request #675 (this record), its `ci` still running a few minutes later: `mergeStateStatus` `BLOCKED`, where #674 read `UNSTABLE` with its checks unfinished before the activation.

So a pull request whose `ci` check has not passed cannot merge into main. No red pull request was merged to show the refusal: GitHub's words for it are not recorded here. The deploy key's bypass is first exercised by the formula commit of the next release.

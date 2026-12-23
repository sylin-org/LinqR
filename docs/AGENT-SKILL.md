# Teach your agent LinqR

Sample prompt:

> Use LinqR to find open tickets with no owner. Show the count on the
> dashboard and the ticket IDs in the queue. Keep the rule in one place.

The [LinqR skill](../skills/linqr/SKILL.md) (CI-tested against `linqr 0.2.0` via `linqr-doc-tests`) gives coding assistants seven playbooks backed by runnable Rust examples. For the dashboard prompt above, it starts with [reusable filters](../skills/linqr/references/queries.md); when the tickets move to SQLite, the [provider playbook](../skills/linqr/references/providers.md) covers checking that the same rows match.

## Installing in a project

From the root of your Rust project, add `linqr` if you have not already:

```sh
cargo add linqr
```

You can either copy [`skills/linqr`](../skills/linqr) directly into your project (see [Install without Node.js](#install-without-nodejs), recommended for teams avoiding `npx`), or install it with the Skills CLI:

```sh
npx skills add sylin-org/LinqR --skill linqr
```

Choose your assistant when prompted. The [Skills CLI](https://github.com/vercel-labs/skills) requires Node.js 22.20 or newer (if you do not have Node.js, see [Install without Node.js](#install-without-nodejs)).

| Goal | Flag |
| --- | --- |
| Target Codex | `--agent codex` |
| Target Claude Code | `--agent claude-code` |
| Install across all projects | `--global` |

Run `npx skills list` from the project root and confirm `linqr` appears. In a new assistant session, try the prompt at the top against [the four tickets](wiki/Run-the-example.md): expect a count of 2, IDs `[41, 43]`, and a single shared filter powering both queries.

## Streaming arrivals

> The API now sends each new ticket as it arrives. Alert the support
> team about open tickets with no owner. Alert the on-call engineer
> about open tickets worth at least 8 points. One ticket can trigger both alerts.

The [arrivals playbook](../skills/linqr/references/arrivals.md) covers registering multiple subscriptions before consuming a stream and handling matches as items arrive. Replaying the four tickets sends ticket 43 to both teams.

## Polling full snapshots

> Every five seconds, poll our storage API for all mounted drives.
> Alert once when a writable drive drops below 1 GiB free. Wait for it
> to recover before alerting on another drop. Show
> unmounts separately. A failed poll must never look like an empty fleet.

The [platform playbook](../skills/linqr/references/platform.md) normalizes free space to bytes, and the [snapshot playbook](../skills/linqr/references/snapshots.md) reconciles drives by host and volume ID. Keeping healthy drives in each snapshot ensures recoveries and unmounts stay distinct.

Two related playbooks cover follow-up questions:

- To find which drives would page if the threshold rose to 2 GiB, see the [rules playbook](../skills/linqr/references/rules.md) to diff filters and generate a witness drive.
- To let operators run commands like `svc where running = true count watch` under per-operator permissions, see the [console playbook](../skills/linqr/references/console.md).

## Sharing with a team

For a project install, commit `skills-lock.json` so teammates can restore the pinned skill into `.agents/skills/` from a fresh checkout:

```sh
npx skills install
```

If your assistant reads from a different path, commit that directory as well or rerun the install for that assistant.

Cargo and the Skills CLI update independently. When upgrading `linqr`, ask your agent to verify the crate version and enabled features in `Cargo.toml`. To update the skill alone, run:

```sh
npx skills update linqr
```

Review the diff and commit the updated lockfile.

## Install without Node.js

From a LinqR checkout, copy [`skills/linqr`](../skills/linqr) into `.agents/skills/linqr/` for [Codex](https://developers.openai.com/codex/skills/) or `.claude/skills/linqr/` for [Claude Code](https://code.claude.com/docs/en/skills). Keep `SKILL.md` and `references/` together; committing that directory shares the playbooks with the team.

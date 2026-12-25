# Teach your agent LinqR

> Use LinqR to find open tickets with no owner. Show the count on the
> dashboard and the ticket IDs in the queue. Keep the rule in one place.

Expect `2` and `[41, 43]` on the [four tickets](wiki/Run-the-example.md).
Then assign ticket 41 to Jo. The same questions should now give `1` and
`[43]`. The [query playbook](../skills/linqr/references/queries.md) covers
saving both questions. Use the [provider playbook](../skills/linqr/references/providers.md)
to check the answers on SQLite.

The [LinqR skill](../skills/linqr/SKILL.md) includes seven playbooks.
CI runs their Rust examples against the source in this checkout. Use the skill and the crate from the same revision.

## Installing in a project

In your Rust project, add `linqr` if needed.

```sh
cargo add linqr
```

Use the [Skills CLI](https://github.com/vercel-labs/skills) with Node.js 22.20 or newer, or [copy the skill](#install-without-nodejs).

```sh
npx skills add sylin-org/LinqR --skill linqr
```

Choose your assistant when prompted or pass a flag.

| Goal | Flag |
| --- | --- |
| Target Codex | `--agent codex` |
| Target Claude Code | `--agent claude-code` |
| Install across all projects | `--global` |

Check `npx skills list` for `linqr`, then try the ticket prompt in a new session.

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

- To find which drives would page if the threshold rose to 2 GiB, see the [rules playbook](../skills/linqr/references/rules.md) to diff filters and generate a witness drive.
- To let operators run commands like `svc where running = true count watch` under per-operator permissions, see the [console playbook](../skills/linqr/references/console.md).

## Sharing with a team

For a project install, commit `skills-lock.json` so teammates can restore the pinned skill into `.agents/skills/` from a fresh checkout.

```sh
npx skills install
```

If your assistant reads from a different path, commit that directory as well or rerun the install for that assistant.

Cargo and the Skills CLI update independently. When upgrading `linqr`, ask your agent to verify the crate version and enabled features in `Cargo.toml`. Update the skill separately.

```sh
npx skills update linqr
```

Review the diff and commit the updated lockfile.

## Install without Node.js

From a LinqR checkout, copy [`skills/linqr`](../skills/linqr) into `.agents/skills/linqr/` for [Codex](https://developers.openai.com/codex/skills/) or `.claude/skills/linqr/` for [Claude Code](https://code.claude.com/docs/en/skills). Keep `SKILL.md` and `references/` together. Committing that directory shares the playbooks with the team.

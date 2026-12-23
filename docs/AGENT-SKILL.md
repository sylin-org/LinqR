# Teach your agent LinqR

> Use LinqR to find open tickets with no owner. Show the count on the
> dashboard and the ticket IDs in the queue. Keep the rule in one place.

The [LinqR skill](../skills/linqr/SKILL.md) gives your coding assistant
seven playbooks with runnable Rust examples. For the dashboard, it can
start with [one reusable filter](../skills/linqr/references/queries.md).
When the tickets move to SQLite, it can follow the
[provider playbook](../skills/linqr/references/providers.md) to check
that the same tickets still qualify.

## Install it in your project

From the root of your Rust project, add LinqR if you haven't already.

```sh
cargo add linqr
```

Then install the skill for your coding assistant.

```sh
npx skills add sylin-org/LinqR --skill linqr
```

Choose your assistant if prompted. The [Skills CLI](https://github.com/vercel-labs/skills)
uses Node.js 22.20 or newer. You can also [install without Node.js](#install-without-nodejs).

| If you want to… | Add this to the install command |
| --- | --- |
| Target Codex | `--agent codex` |
| Target Claude Code | `--agent claude-code` |
| Use the skill across your projects | `--global` |

Run `npx skills list` from the project root and look for `linqr`.
Open a new session in the project and try the prompt above with
[the four tickets](wiki/Run-the-example.md). Expect a count of **2** and IDs `[41, 43]`.
Ask the agent to run the test and show which filter both answers use.

## What happens when tickets start arriving?

> The API now sends each new ticket as it arrives. Alert the support
> team about open tickets with no owner. Alert the on-call engineer
> about open tickets worth at least 8 points. One ticket can trigger both alerts.

The [arrivals playbook](../skills/linqr/references/arrivals.md) shows how
to register two rules before reading the stream and handle every match
while the stream stays open. Replay the four tickets and check that
**ticket 43** reaches both teams.

## What if each poll returns the entire inventory?

> Every five seconds, poll our storage API for all mounted drives.
> Alert once when a writable drive drops below 1 GiB free. Wait for it
> to recover before alerting on another drop. Show
> unmounts separately. A failed poll must never look like an empty fleet.

The [platform playbook](../skills/linqr/references/platform.md) normalizes
free space to bytes. The [snapshot playbook](../skills/linqr/references/snapshots.md)
compares drives by host and volume ID. Keep healthy drives in the snapshot
so a recovery and an unmount produce different results.

- **Who would get paged if we raised the threshold to 2 GiB?**
  [Compare the rules](../skills/linqr/references/rules.md) and ask for a
  drive that only the new rule catches.
- **Can operators type `svc where running = true count watch`?**
  [Build a query language](../skills/linqr/references/console.md) that
  respects each operator's permissions.

## Share it with your team

For a project install, commit `skills-lock.json`. Teammates can restore
the recorded version into `.agents/skills/` from a fresh checkout.

```sh
npx skills install
```

If your assistant reads a different directory, commit its project skill
folder too, or repeat the install for that assistant.

Cargo and the Skills CLI update independently. When you upgrade LinqR,
ask the agent to check the crate version and enabled features in your
project. To update just the LinqR skill, run the command below, review
the changes and commit the updated lockfile.

```sh
npx skills update linqr
```

## Install without Node.js

From a LinqR checkout, copy the entire [`skills/linqr` directory](../skills/linqr)
into your project at `.agents/skills/linqr/` for
[Codex](https://developers.openai.com/codex/skills/) or
`.claude/skills/linqr/` for [Claude Code](https://code.claude.com/docs/en/skills).
Keep `SKILL.md` and `references/` together. You can commit that directory
so everyone on the team gets the same playbooks.

# Contributing

Bug reports, fixes and ideas are welcome. Everyone who takes part follows the
[code of conduct](CODE_OF_CONDUCT.md).

## Before you write code

- A small fix can come as a pull request right away.
- For anything larger, open an issue first and agree on the design there. That
  holds above all for the formats in stable memory, the GQL dialect and the canisters' interfaces.
- Report a vulnerability as [`SECURITY.md`](SECURITY.md) says, not in an issue.

[`AGENTS.md`](AGENTS.md) has the design rules and the checks, for people and for agents.

## Your pull request

CI runs on a pull request from a fork once a maintainer has looked at it and
approved the run, each time. A maintainer decides what is merged.

## License of what you contribute

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall
be dual licensed under the [Apache License, Version 2.0](LICENSE-APACHE) and
the [MIT license](LICENSE-MIT), without any additional terms or conditions.

You keep the copyright in your contribution. "The Gleaph authors" in the
license files are all who have contributed.

## Sign off your commits

Sign off each commit with `git commit -s`. It adds a line with your name and
the email address of the commit:

    Signed-off-by: Your Name <you@example.com>

With it you certify the
[Developer Certificate of Origin 1.1](https://developercertificate.org): that
you have the right to submit the contribution under the licenses above. If you
wrote it for your employer, or in your working hours, make sure first that your
employer agrees.

- Use a name that you go by and can be reached under. It need not be your legal
  name, and GitHub's `noreply` address will do.
- The line is public and stays in the history for good.
- To sign off commits that you already made:
  `git rebase --signoff origin/main`.

## If you use AI

You may.

- Say so in the pull request, or add a line `Assisted-by: <tool>` to the commit.
- Read all of it before you submit it, and be able to explain it in your own
  words. It is your contribution, and you answer for it.
- Only a person can sign off. A tool must not add `Signed-off-by` by itself.
- Issues and pull requests that a tool opened without a person looking at them
  are closed.

---
name: release-notes
description: House style for release notes. Load it before you write release notes or a changelog entry.
---
# Release notes

Write for people who use the project, not for the people who built it.

1. Read every commit in the range with `list_commits`. Open a commit with `show_commit`
   only when its subject doesn't say what changed for users.
2. Drop commits users can't notice: refactors, tests, CI, formatting, internal docs.
3. Group what is left under these headings, in this order, and leave out empty ones:
   - **Breaking changes**: what stops working and what to do instead.
   - **New**: features and options users can now use.
   - **Fixed**: bugs users could hit, described by the symptom, not the cause.
4. One line per change, starting with a verb in the past tense: "Added", "Fixed",
   "Removed". Merge commits that make one change together.
5. End with a one-line summary of the release, and nothing after it.

Never invent a change that isn't in the commits. If the range is empty, say so in one line.

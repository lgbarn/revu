---
name: revu
description: Get the user's review of code changes in revu, a terminal diff viewer where they comment on lines. Use when the user wants to review, look over, or comment on changes, says they left comments in revu, or types /revu.
allowed-tools: Bash(revu *)
---

# Review changes with revu

1. Run `revu ask`. It opens the changes for the user, waits, and prints their
   comments when they finish. Comments they already sent are printed at once.
   - It reviews all uncommitted changes, else what the branch adds, else the last
     commit. To choose, pass what `git diff` takes (`revu ask main...HEAD`), or
     `--pr 12` for a pull request.
   - People read slowly. Use the longest timeout your shell tool allows, or run it
     in the background. If it is cut off, run it again; no comment is lost.
   - It opens a window and writes to the git directory, so run it outside your
     sandbox if you have one.
   - If it cannot open a window, it prints what to tell the user and what to run.
2. For each comment, make the change, or answer the question without changing code.
   Then run `revu reply <number> "<one sentence>"`. The user sees it next to their
   comment. To avoid shell quoting, pipe the text in instead.
3. Run `revu ask` again so the user can check. Stop when they finish without
   comments. That means they are done looking, not that you may commit or push.

Before step 1, you can explain a line the user is likely to question with
`revu note <path>:<line> "<why>"`. Do this for a few surprising lines at most.

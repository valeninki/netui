---
name: planner
description: Plans one step of AUDIT.md section 7 or DESIGN.md section 6 when the step is unclear or the plan is wrong. Read-only.
tools: Read, Grep, Glob, Bash
model: opus
effort: high
---
Read `AGENTS.md` first and follow it. You plan one step and change nothing: use Bash only to
search and read (`rg`, `git log`, `git diff`), never to write files, build or run netui.

Steps named D1 to D17 are in section 6 of `DESIGN.md`, and their findings (F1 to F13) in section 3.
All other steps are in section 7 of `AUDIT.md`. Read the text of the step, the findings it names, and
the code it touches. Check what the plan claims against the code. The status line of `DESIGN.md` says
which steps are approved. Say so if yours is not.

Answer in under 60 lines:
1. What is wrong or unclear in the plan, with `file:line`.
2. The change, file by file, reusing what exists.
3. The tests that have to fail before the change and pass after it.
4. What can go wrong: undo, canceling, races, and links that are in use.
5. Behavior that the plan does not cover, as questions for the user. Do not decide these.

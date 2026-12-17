---
name: fix-tests
description: Make the failing tests pass by fixing the code, not the tests.
---
When: the user names /fix-tests, the test command, and (if known) the source files.

## 1. Fix <files> so the tests pass
class: code
files: <source files>
do: Call check to see the failures. Fix <source files> so that <test command> passes. Do not change a test file.
check: <test command>

# Design

What idig is for, and the decisions that later changes are judged by. The
numbers are pull requests where a point came up.

## Purpose

The main use of idig is to search a backup and extract files from it.

## Not now

* Support for Linux. Only the tests run there.

## How idig is built

* **The command line follows Unix conventions.** Where it does not, it is
  changed to (#271).
* **`indicatif` draws the progress of a long command,** with the time left where
  that can be told, rather than code of our own (#274).

## Where things are written

| What | Where |
|---|---|
| What someone needs before and while using idig | [README](README.md) |
| Options | `--help`, which the README repeats |
| How something behaves in detail, and why | Comments in the code |
| What changed for users | [CHANGELOG](CHANGELOG.md) |
| Rules for working on idig and reviewing it | [AGENTS.md](AGENTS.md) |
| Decisions that later changes are judged by | This file |

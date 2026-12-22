# The Pith Book

A short book about writing servers in Pith. You start with one line that
prints a message and end with a small uptime checker that watches your sites,
serves a status page and shuts down politely.

It assumes you have programmed before, in any language. It doesn't assume you
have seen Pith, or that you care how compilers work.

## Getting started

1. [Why Pith](why.md)
2. [Your first program](first-program.md)

## The language

3. [Values and functions](values.md)
4. [Structs, enums and match](shapes.md)
5. [When things go wrong](failure.md)
6. [Lists and maps](collections.md)
7. [Modules and tests](modules-and-tests.md)

## Many things at once

8. [Tasks and channels](tasks.md)
9. [Sharing without races](sharing.md)

## A server

10. [A page to look at](web.md)
11. [Leaving it running](running.md)

## Before you rely on it

12. [Where memory goes](memory.md)
13. [Rough edges](rough-edges.md)

The finished program is in [examples/lookout](../../examples/lookout). When you
want every option of one feature, the reference notes in [docs/](..) go deeper
than this book does.

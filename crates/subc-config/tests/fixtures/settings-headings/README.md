# Settings heading fixtures

Each case directory contains `page.md` (the Markdown input), `schema.json`
(the settings schema), and `expected.json` (the expected ids and coverage).

`heading_ids` lists `{ "line": 1, "id": "/key" }` entries in page order, with
1-based line numbers in `page.md`. It lists only explicit Settings id overrides;
headings not listed here keep their normal ids.

`coverage` contains `section_found`, `missing`, `unknown`, and `duplicate`.
The three key lists are sorted and contain no repeated entries.

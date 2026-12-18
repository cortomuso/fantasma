# Italian Wikipedia fixtures

`tests/itwiki.rs` serves these from a local stub. They were trimmed from MediaWiki API responses
fetched on 2026-12-15.

The `.wiki` files are the squad section (`== Rosa ==` up to `== Calciomercato ==`) of three
Italian Wikipedia pages, written by Wikipedia contributors and licensed under
[CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/). Everything else on each page is
cut. Each file is the section as it stood at this revision:

- [Football Club Internazionale Milano 2026-2027](https://it.wikipedia.org/w/index.php?oldid=153816895), revision 153816895
- [Udinese Calcio 2026-2027](https://it.wikipedia.org/w/index.php?oldid=153791815), revision 153791815
- [Bologna Football Club 1909 2026-2027](https://it.wikipedia.org/w/index.php?oldid=153801886), revision 153801886

`revisions.json` holds the six newest revisions of each page up to that one: ids, timestamps and
tags. `pageprops.json` holds what the API returned for the articles the three squads link to: the
Wikidata item of each, one redirect, and one article not yet written.

`articles.json`, `labels.json` and `players.json` are Wikidata data, under CC0, in the Query
Service's format. The first gives each club's Italian Wikipedia article. The second gives the
labels of three players, fetched on 2026-12-15. The third gives two of them with their birth
dates and positions and the references for each, taken from `../squad-Q631.json`.

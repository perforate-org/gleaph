# `assistant` — personal assistant graph type (dev)

Role: **dev** graph type for the prepared-routing similarity gate. It must not be reported as held-out evidence: the
catalog was written by someone who had read sample questions from the source.

Status (2026-11-16): graph type, catalog, question pool and the first annotator's labels exist.
**The second annotator has not labelled yet, nothing is adjudicated, `eval/dev.jsonl` does not
exist, nothing is loaded into a Router, and no routing result exists.**

## Source

MASSIVE 1.1 (Amazon), CC BY 4.0. English utterances are requests that crowd workers wrote for a
voice assistant (the SLURP dataset); the Japanese rows are those utterances localized by native
crowd workers, with names and places replaced. English and Japanese rows are aligned by id.

Citation: FitzGerald et al., *MASSIVE: A 1M-Example Multilingual Natural Language Understanding
Dataset with 51 Typologically-Diverse Languages*, ACL 2023.

## Graph type

Seven node labels (Contact, Event, Place, Email, List, ListItem, Alarm) and seven edges. It is not
the item/connector/team template the routing model trained on: two different edges join Contact
and Event (`ATTENDS`, `ORGANIZED_BY`), `REPLY_TO` is a self-edge on Email, List to ListItem is a
containment hierarchy, and Alarm has no edge.

MASSIVE has no schema. The labels and properties were chosen to hold what its calendar, email,
lists and alarm scenarios talk about.

## Catalog

Fourteen read-only prepared queries. They are finer than MASSIVE's intents on purpose, so that one
source intent spreads over several operations:

| Area | Operations |
| --- | --- |
| Calendar | `events-on-day`, `next-event`, `event-start-time`, `events-with-contact`, `events-at-place` |
| Email | `recent-emails`, `emails-from-contact`, `replies-from-contact`, `emails-about` |
| Contacts | `contact-details` |
| Lists | `list-items`, `all-lists` |
| Alarms | `active-alarms`, `next-alarm` |

Descriptions say what an operation returns and contain no example questions. The movie demo's
descriptions do carry example phrasings that were tuned on its evaluation set; doing that here
would make the gate measure the description writer.

`gleaph prepared plan` accepts all fourteen sources. That is local validation only: the queries
have not been registered against the graph type, so type checking by the Router is not verified.

What the author had seen before writing the catalog: about ninety sampled utterances across
thirteen MASSIVE intents, in both languages. The pool below was drawn afterwards and the catalog
was not changed after looking at it.

## Question pool

`eval/pool.jsonl`: 192 rows, 96 MASSIVE ids from the `test` partition, each in English and
Japanese. Drawn by `gates/routing/scripts/sample-massive-pool.py` with a fixed seed, stratified by
source intent:

| Group | Source intents | ids |
| --- | --- | ---: |
| May be answered by the catalog | `calendar_query`, `email_query`, `email_querycontact`, `lists_query`, `alarm_query` | 46 |
| Commands in the same scenarios | `calendar_set`, `calendar_remove`, `email_sendemail`, `email_addcontact`, `lists_createoradd`, `lists_remove`, `alarm_set`, `alarm_remove` | 22 |
| Border the catalog | `recommendation_events`, `datetime_query`, `social_query` | 10 |
| Unrelated | weather, factoid, music playback, lights, news, chit-chat, transport, cooking | 18 |

The group is a sampling stratum, not a label. A `calendar_query` utterance can ask for something no
operation returns (the venue of an event, for example), and whether it is in scope is the
annotators' decision.

`source_label` holds the MASSIVE intent. **Annotators must not see it.**

## Known limits

- The requests were written for a voice assistant and some depend on context the graph does not
  hold ("this song", "the list").
- Japanese rows are localized, not written by Japanese users of a product.
- Relative dates ("tomorrow", "next week") are in the questions, but the slot extractor resolves
  years and decades only. A question that states its value is not `expect_incomplete`; the label
  describes the question, not what the extractor can do today. A later step could detect
  relative-date vocabulary and resolve it against the current time; that needs a decision on whose
  time zone "tomorrow" means, and is not designed yet.
- One source, two authoring modes. This type alone says nothing about asker diversity.

## First annotator pass (2026-11-16)

`eval/annotations/annotator-1.jsonl`: all 192 rows, labelled by a model-based annotator that was
given `gates/routing/LABELLING.md`, the graph type, the fourteen prepared sources and the questions
in shuffled order, and nothing else. It did not see `source_label`. These are one annotator's
labels, not gold.

| | Rows |
| --- | ---: |
| An operation answers it | 71 (36 English, 35 Japanese) |
| No operation answers it | 121 |
| Operation matches but a value is missing | 6, all `list-items` |
| Marked unsure | 41 |

In scope by sampling group: 71 of the 92 rows drawn from query intents, and none of the 100 rows
drawn from command, bordering or unrelated intents. English and Japanese labels differ on 2 of 96
ids.

Per operation: `active-alarms` 17, `events-on-day` 13, `contact-details` 12, `recent-emails` 8,
`list-items` 8, `event-start-time` 6, `all-lists` 5, `emails-from-contact` 4, `emails-about` 2.
**Five operations received no question**: `events-at-place`, `events-with-contact`, `next-alarm`,
`next-event`, `replies-from-contact`. In this pool they act only as distractors, and the
near-identical pairs they were written to form are not exercised.

Questions the rules did not settle, as reported by the annotator:

- a question that states both an event title and a day fits `event-start-time` and `events-on-day`;
- "next week" against an operation that takes a single day;
- a count ("how many lists") against an operation that returns the list;
- whether mail the user sent is in the graph (`emails-about` returns no recipient);
- public events against calendar events when a place is named;
- a request that mixes a lookup with a change ("I got an email from Bill, I need to answer it");
- a statement with no request ("I have my clothes list"), and bare fragments ("alarm settings");
- "all my alarms" against an operation that returns only enabled ones;
- polite requests ("can you ...") as `question` or `command` in `style`.

The rules are left unchanged until the second annotator has labelled, so that both worked from the
same text.

## Next

1. Second annotator fills `eval/annotations/annotator-2-sheet.tsv` (58 rows) from
   `gates/routing/LABELLING.md` and the catalog, without opening `annotator-1.jsonl`. Write `-` in
   `expected_op` when no operation answers the question and `y` in `incomplete` when a value is
   missing.
2. `python3 gates/routing/scripts/agreement.py eval/annotations/annotator-1.jsonl
   eval/annotations/annotator-2-sheet.tsv` reports Cohen's kappa and the disagreements.
3. Adjudicate, amend the rules for the unsettled cases above, write `eval/dev.jsonl`, run the pinned
   artifact and record the baseline.

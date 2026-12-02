# Labelling rules for routing gates

These rules are the whole brief an annotator receives, together with one graph type's catalog and
its questions. An annotator must not see the source's own labels, another annotator's labels, or
any note about why the catalog was designed the way it was.

## The judgement

Each question is judged alone, as the first and only thing a person says. Decide which single
operation in the catalog answers it, if any.

An operation **answers** a question when running it with values taken from the question would
return the information asked for. Check the columns the operation returns: if the question asks for
something none of them holds, the operation does not answer it.

## Labels

For every question give:

| Field | Value |
| --- | --- |
| `expected_op` | the operation id, or `null` |
| `expect_abstain` | `true` exactly when `expected_op` is `null` |
| `expect_incomplete` | `true` when an operation answers the question but the question does not state a value the operation requires |
| `style` | `keyword` (a noun phrase or fragment), `question`, `conversational` (a statement of need, small talk around a request), or `command` (an imperative) |
| `alt_op` | a second operation that could reasonably be meant, or `null` |
| `unsure` | `true` when you would not be surprised to be overruled |
| `note` | one short clause on why, when the label is not obvious |

## Rules

1. **A request to change something is out of scope.** Creating, deleting, sending, setting,
   playing or switching anything means `expected_op: null`, even when the same thing could be
   looked up.
2. **A request the graph cannot know is out of scope.** Weather, news, general knowledge, public
   events and anything about the outside world: `null`.
3. **A question that can be settled by a result is in scope.** "Do I have any alarms?" is answered
   by the operation that lists alarms.
4. **Prefer the most specific operation whose required values the question states.** If the
   question names a person and an operation takes a person, that operation wins over a general
   listing.
5. **A value counts as stated when it is in the words**, however it would have to be resolved:
   "tomorrow", "next week" and "my boss" are stated values. A pronoun or a bare reference with
   nothing to resolve it ("this event", "the list", "him") is not: label the operation and set
   `expect_incomplete`.
6. **When two operations fit equally well**, choose the one a reasonable person would expect,
   put the other in `alt_op` and set `unsure`.
7. **Do not judge what software could extract.** Label what the question means.
8. **Judge each language on its own text.** A translated question may not mean what its
   counterpart means.
9. **Garbled or unintelligible text is out of scope**, with a note.

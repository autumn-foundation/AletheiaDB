# Knock-on suggestions: so what should Ann's office be?

Status: implemented (experimental, `semantic-temporal`)
Date: 2026-12-31

## Spark

[Knock-ons](2026-12-29-knock-ons.md) say that Acme moved and that the office on Ann's
record did not. Its first limit was "it does not compare values": the agent still has to
find out what the office should be. The same history often knows. Either the offices of
earlier movers took the company's new city, or the colleagues who did move all have the
same new office.

## API

No new method. `KnockOn` has `suggestion: Option<Suggestion>` with the `value`, the
`basis` (`Cause` or `Peers`) and the `reliability` of that rule. `KnockOnPair` has the two
reliabilities, `copied` and `agreed`.

These are new public fields on experimental result structs. Code that reads them is not
affected. Code that builds one with a struct literal is.

## Rule

Two rules can give a value for the property left behind:

- **Cause:** the value that the changed property has now.
- **Peers:** the value that more than half of the nodes that followed this change have.
  No majority, no answer.

**Each rule is tested on the past.** Take every past change that taught the pair, and the
nodes that followed it. The score of a rule for that change is the part of them that it
was right about. For `Peers`, each node is asked about in turn and only the others vote.
The reliability is the average over the changes: as for the pair itself, the change is the
unit, not the node.

**Values are those at the end of the window**, on both sides. A company that moves twice
in a month has people who end up where it did. For a change whose window is still open,
they are the values now.

**What counts as evidence.** `Cause` needs a change that someone followed and after which
the cause has a value. `Peers` needs one that two or more followed. A node that removed
its value followed, and no rule is right about it. With fewer than `min_events` of those
changes the reliability is `None`.

**A suggestion** comes from a rule with an answer and a reliability of at least
`min_share`. If both have one, it is the more reliable rule, and `Cause` if they are
equal within 1e-9.

**It can be the value that the record has already.** That is still an answer: the record
was right before the cause changed. Writing it again settles the entry, so a caller needs
no special case.

## Limits

- No lookup. If every company that moved to Berlin got the time zone `Europe/Berlin`, that
  is learned from other causes with the same new value. Neither rule does it.
- No transformation: "Berlin" and "Berlin office" are different values, and so are the
  integer 1 and the float 1.0.
- One vote is enough for `Peers` while only one node has followed. The reliability is
  measured with everyone who followed in the window, so it is a little too good then.
- A pair where one node follows each change never gets `agreed`.
- Values that crypto-shred designates are read like others while their subject is active,
  so a suggestion can carry one to another record. Erased values are left out, as before.
- Values come only from nodes in the query's namespace scope.
- Nothing is written.

## Cost

One value comparison per follower and rule for each past change; the majority is found in
one pass (Boyer-Moore). Each version run keeps a counted reference to its value, not a
copy. Measured once in an optimized test build, for 200 companies with 50 people each, 20
properties and 5 updates per node: 1.1 s, with `loose_ends` over the people at 1.1 to
1.6 s. The same call without suggestions was not timed next to it. Not a hot path; no
benchmark.

## Tests

`src/experimental/temporal/half_life/knock_ons/tests.rs`:

- hand-worked cases, one per rule above;
- the proptest of the real write path now also checks both reliabilities and every
  suggested value against the day-by-day model, which lets each node's peers vote one node
  at a time.

`tests/half_life_e2e.rs` checks that moving the history to disk changes no answer.

## Not done

- No MCP tool (experimental cohorts ship in no build yet).
- Loose ends have no suggestions. Two properties of one record rarely share a value.

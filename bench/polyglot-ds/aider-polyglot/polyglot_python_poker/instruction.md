# Instructions

Pick the best hand(s) from a list of poker hands.

See [Wikipedia][poker-hands] for an overview of poker hands.

[poker-hands]: https://en.wikipedia.org/wiki/List_of_poker_hands

----
Use the instructions above to modify the supplied files: poker.py
Don't change the names of existing functions or classes, as they may be referenced from other code like unit tests.
Only use standard libraries; don't install additional packages.

## API notes

- `best_hands(hands)` takes a list of hand strings (each `"2H 3D 5S 9C KD"`-style) and returns a **list of the best hand strings** (more than one when tied), in the same format.
- Invalid hands (not 5 cards, bad rank/suit) may raise `ValueError`; the tests only use valid hands.

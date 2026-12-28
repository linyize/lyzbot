# Instructions

Manage robot factory settings.

When a robot comes off the factory floor, it has no name.

The first time you turn on a robot, a random name is generated in the format of two uppercase letters followed by three digits, such as RX837 or BC811.

Every once in a while we need to reset a robot to its factory settings, which means that its name gets wiped.
The next time you ask, that robot will respond with a new random name.

The names must be random: they should not follow a predictable sequence.
Using random names means a risk of collisions.
Your solution must ensure that every existing robot has a unique name.

----
Use the instructions above to modify the supplied files: robot_name.py
Don't change the names of existing functions or classes, as they may be referenced from other code like unit tests.
Only use standard libraries; don't install additional packages.

## API notes

- `Robot().name` returns a name matching `^[A-Z]{2}\d{3}$`; the name is stable until `reset()`.
- `reset()` discards the current name so the next `.name` returns a **different name that this robot has never had before** (tests re-seed `random` before reset, so simply regenerating from the same RNG state would repeat — track used names).
- Two different robots must never get the same name.

# Borril docs

These docs record two things: why Borril is built the way it is, and what still needs to be done. Current behaviour, exact defaults, flags and tables live in the code, its doc comments and `AGENTS.md`; the design entries link to the files that own them instead of copying them.

- [Design decisions](design/README.md): the choices the architecture rests on, and the reasons for them, split by topic under [`design/`](design/).
- [Goals](goals/): one document per piece of work, each stating the goal, why it matters and how we'll know it's done.

When a goal is reached, delete its document. When a decision changes, update its entry under [`design/`](design/) and rewrite it with the new reason.

# Notes for coding agents

This is an ALBEDO app: React-shaped `.tsx` compiled and served by one binary,
with its database, sign-in and live updates built in. Most of what other stacks
ask you to write — API routes, an ORM, migrations, WebSocket code, access
checks — does not exist here, because the compiler derives it from the
components. Write less, and let the build tell you what it derived.

## The pieces you write

- **Pages** are files under `src/routes/`. `src/routes/notes.tsx` is `/notes`;
  `src/routes/room/[id].tsx` is `/room/:id` and receives `params.id`.
- **Data** is declared in the `forge` block of `albedo.config.ts`. Declaring a
  collection creates its table; there is no migration folder.
- **Reads** are `useSharedSlot(...)`. They are live: every open tab updates when
  the data changes, with no subscription code.
  - `useSharedSlot(messages.where({ room: params.id }))` reads one partition.
  - `useSharedSlot(notes.where({ owner: user.id }))` reads the signed-in
    user's rows, on a collection declared with `partition_by: "owner"`.
    **This is the access rule** — there is no separate policy to write, and
    none to forget. On such a collection, leave `owner` out of `append`: the
    server fills it in from the signed-in user and refuses anyone else's id.
- **Writes** are actions: `export const add = action(({ form }) => append("notes", { … }))`,
  posted by `<form action="action:add" method="POST">`. Use `append`, `update`
  and `remove`. Only the user who added a row can change it, unless the
  collection says `edit: "anyone"`.
- **Gates** are `export const auth = "required"` (or `{ role: "admin" }`) in a
  route file. A page's gate covers every action and `on*` handler the page
  renders — declared in the route file, a layout, or a component. If pages with
  different `auth` render the same named action, the build refuses: declare the
  action in the route file whose rule should govern it.

## Before you say you are done

Run:

```sh
albedo exposure --check
```

`EXPOSURE.md` states, in plain sentences, who can open each page, which rows it
reads, who can run each action and what it writes. It is derived from the
source, so it cannot be out of date — `--check` fails when your change altered
any of it.

When it fails, **do not just regenerate it.** Show the person you are working
for the lines that changed and ask whether that is what they want. If it is,
run `albedo exposure --write` and include `EXPOSURE.md` in the change, so the
change is reviewed by what it does rather than by its diff. Read its
"Worth a look" section either way.

`exposure.never` in `albedo.config.ts` holds the owner's promises — sentences
like `"anyone changes guestbook"`. `albedo build` fails while one is broken.
**Never edit, weaken or delete a promise to make a build pass.** A broken
promise means your change does something the owner said must not happen: undo
that part, or stop and ask them. A promise marked NOT PROVEN means a write
hides where the compiler cannot follow it (a namespace import, a value built
at run time); restructure so the write is visible.

`albedo exposure --json` gives the same facts as JSON, and `albedo doctor`
reports what the compiler decided about each route.

## Rules that are easy to get wrong

- Do not guard a live list: write `rows.map(...)`, never `(rows || []).map(...)`.
  The guard hides the read from the compiler and the list stops updating.
- Give every row a `key={row.id}`.
- A collection with `partition_by` has no whole-collection value: read it with
  `.where({ <partition column>: … })`.
- Secrets are `{ env: "NAME" }` in `albedo.config.ts`, never literals.
- `albedo dev` runs the app with live reload; `albedo test` runs `*.test.tsx`.

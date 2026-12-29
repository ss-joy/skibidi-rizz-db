# Skibidi Rizz DB

A fast desktop client for SQLite, PostgreSQL and MySQL.

## Installing

**Ubuntu 22.04 or later, Debian 12 or later:** download the file ending in `.deb` from the
[latest release](https://github.com/ss-joy/skibidi-rizz-db/releases/latest) and open it with a
double click, then click **Install**. Skibidi Rizz DB is in the applications menu afterwards.

If a double click does nothing, open a terminal in the download folder instead:

```sh
sudo apt install ./skibidi-rizz-db_*_amd64.deb
```

`sudo apt remove skibidi-rizz-db` removes it again; your saved connections stay.

**Windows 10 or 11 (64-bit):** download `skibidi-rizz-db.exe` from the
[latest release](https://github.com/ss-joy/skibidi-rizz-db/releases/latest) and double-click it. There is
nothing to install. Windows may say that it "protected your PC", because the program is not
signed: click **More info**, then **Run anyway**.

If Windows blocks it without a **Run anyway** button, Smart App Control is on. It refuses
programs that are not signed, so Skibidi Rizz DB does not run on that computer for now.

**Other Linux systems, or without installing:** the program is also a single executable,
`skibidi-rizz-db`, that runs from anywhere, such as a USB stick.

```sh
chmod +x skibidi-rizz-db                             # once, after downloading
./skibidi-rizz-db                                    # open the last database, or pick one
./skibidi-rizz-db data.db                            # open a SQLite file
./skibidi-rizz-db postgres://user:password@host/db   # or mysql://…
./skibidi-rizz-db --install                          # optional: add it to the applications menu
```

`--install` copies the program to `~/.local/bin`; `--uninstall` removes it again. With the
`.deb` you need neither.

## Using it

- Click a table to see its rows. Scroll or drag the scrollbar anywhere: only
  the rows on screen are fetched, so table size hardly matters.
- Click a column header to sort; click again to reverse.
- Filter rows with the box above them: type text to find it in any column, or a
  condition such as `country = 'DE' and id > 100`, then press Enter. Columns are
  suggested as you type: Tab takes the first one, ↓ shows them all. Right-click a
  cell to keep or leave out its value, or a column header to start a condition.
- Double-click a cell to change it, or press Enter or F2. Changed cells are
  marked until you press **Save** (Ctrl+S), which writes all of them or none;
  **Discard** drops them. Right-click a cell to set it to NULL or undo its change.
  Views and the server's own tables are read-only.
- **+** next to "Columns" adds a row at the end, and the **trash icon** marks the
  selected rows to be deleted. Both wait for **Save**, together with changed
  cells. Right-click rows to duplicate them, or to keep them after all. Fields
  left empty in a new row get their default, or the next number.
- To delete many rows, click the check mark next to the trash can.
  Every row gets a box: tick them, with Shift for a whole range, or the box at the
  top for all of them, and press **Delete … rows**. Sorting keeps
  the ticks, another filter clears them. Up to 20,000 rows wait for **Save**; "all
  rows" of a larger table are deleted at once, after asking.
- **Columns** next to it chooses which columns to show; **Only** shows a single
  one. Copying and exporting leave hidden columns out, row details keep them.
- Point at a cell that refers to another table and click its arrow to open that
  row, or Ctrl+click the cell. Right-click any row, or look at its details, for
  the rows in other tables that refer to it. They open in a tab of their own.
- In the row details, click the name above a long value to fold it or open it again.
  Very long ones start folded. It stays that way for the other rows of the table.
- Query tabs suggest tables, columns and keywords while you type, depending on
  where you are: tables after `from`, and only the columns of `c` after `c.`. Tab
  or Enter takes one, ↓ and ↑ choose, Esc closes the list, Ctrl+Space opens it.
- **History** in a query tab, or Ctrl+H anywhere, lists the queries you ran, also
  before the last start. Type to search, click one to open it in a query tab, or
  click ▷ to run it again. Queries that change data, call a function Skibidi Rizz DB does not
  know, or ran in another database, are only opened, so that you can look at them
  first.
- The house at the top left leads back to all connections.
- The next start opens the database again that was open last, with its tabs: tables
  with their filters, order, hidden columns and the place you were at, and queries.
  Every database has its own tables. They load when you look at them, so many tabs
  don't slow down the start.
- The sidebar counts and lists every database and schema, the server's own ones
  last and folded.
- On PostgreSQL and MySQL, **+** and the **trash icon** next to the database name
  create and delete databases.
- Point at a table and click **…**, or right-click it, to query, copy or delete
  it. **Select** lets you tick several tables, also with Shift, and delete them
  together.
- The download button exports to CSV or JSON. Values are written as they are, also
  those that a spreadsheet would take for a formula, such as `=1+1`.
- Large PostgreSQL views have no order of their own, so rows can be missing or show up
  twice while you scroll. Sort by a column with different values to prevent that.
- To make a table, click **+** next to the table search. To change one, right-click it
  and choose **Edit table…**: rename it, or add, rename, change and delete columns.
  **Show SQL** shows what will run. Either all changes are made or none. A default can
  be a plain value such as `open`, or an expression such as `now()`. Keys, indexes and
  foreign keys of existing tables are changed with a query.
- To import a CSV file, click the button next to the table search for a new table,
  or right-click a table and choose **Import CSV…** to add rows to it. The separator,
  the encoding and the types are found out from the file, and columns are matched
  by name; all but the encoding can be changed before anything happens. Either every
  row is imported or none, and an error names the line. Dates have to look like
  `2024-12-31`, and numbers like `1234.5`. An empty field becomes NULL, `""` an empty
  text.

| Shortcut | Action |
| --- | --- |
| Ctrl+P | Go to a table |
| Ctrl+T / Ctrl+W | New query / close tab |
| Ctrl+Enter | Run the statement at the cursor |
| Ctrl+Shift+Enter | Run all statements |
| Ctrl+H | Queries you ran before; Enter opens one, Ctrl+Enter runs it again |
| Ctrl+Space | Show suggestions in a query |
| Ctrl+F | Filter rows |
| Ctrl+Shift+F | Search the table list |
| Enter / F2 | Edit the selected cell |
| Shift+Enter | New line while editing; then Ctrl+Enter to finish |
| Tab / Esc | Finish and edit the next cell / cancel |
| Ctrl+Enter | Open the row that the selected cell refers to |
| Insert / Delete | Add a row / mark the selected or ticked rows to be deleted |
| Ctrl+S | Save all changes |
| Shift+click on a box | Tick all rows in between; Esc hides the boxes |
| Space | Show all fields of the selected row |
| Ctrl+C | Copy the selected cells |
| Ctrl+Tab | Next tab |
| Ctrl++ / Ctrl+- / Ctrl+0 | Larger / smaller / normal text, also Ctrl+mouse wheel |
| F5 | Refresh, or run in a query tab |

Saving finds a row by its primary key and stops if someone else changed the
value in the meantime. A row marked to be deleted is deleted even if someone changed
its other values. In a table without a key, all values together have to
match exactly one row. Rows are deleted first, then changed, then added. MySQL tables
without transactions, such as MyISAM, can't take back what was done: if a change fails
there, the ones before it are saved, and Skibidi Rizz DB says so.

## Settings and passwords

Connections, open tabs with their filters, and unfinished queries are kept in
`~/.config/skibidi-rizz-db/settings.json`, on Windows in
`%APPDATA%\skibidi-rizz-db\settings.json`. That includes a password you type into a query and
leave open there.
Set `SKIBIDI_CONFIG_DIR` to keep them elsewhere, such as next to the program on a
USB stick.

With "Remember password" ticked, the password goes into the password store of your
system: GNOME Keyring or KWallet on Linux, Keychain on a Mac, the Credential Manager
on Windows. The settings file only notes that it is there. Passwords that older
versions wrote into the file are moved the first time you connect.

If there is no such store, Skibidi Rizz DB says so and offers to keep the password in the
settings file, **as plain text** that only your user can read. Passwords in the store
stay on that computer: on another one, Skibidi Rizz DB asks for them once.

How a connection is protected is chosen with **Encryption**, or with `?sslmode=` in a
URL. The default, Prefer, encrypts when the server can, like `psql` does. That is no
protection against someone who controls the network: for a server across the internet
choose Verify, which also checks who answers.

The queries you ran are kept next to it in `history.jsonl`, also readable only by
your user: the last 5,000 different ones. Statements that set a password, such as
`CREATE USER … PASSWORD '…'`, are left out, and so are those longer than 64 KB and
all after the first 100 of one **Run all**. **Clear** in the history empties it.

## Requirements

On Windows: 64-bit Windows 10 or 11.

On Linux: a 64-bit Intel or AMD computer with glibc 2.31 or later, a Vulkan or OpenGL driver, and X11
with `libxcb` and `libxkbcommon-x11`, which nearly every desktop has. On Wayland it
runs through XWayland.

## License

Skibidi Rizz DB is open source under the [MIT license](LICENSE): anyone may use, change and share
it. `dist/THIRD-PARTY-LICENSES.txt` has the licenses of the libraries inside it. Keep
both files with the program when you pass it on.

## Building

Install [Rust](https://rustup.rs), then on Debian or Ubuntu:

```sh
sudo apt install build-essential pkg-config libfontconfig-dev libxkbcommon-x11-dev libxcb1-dev
cargo build --release    # creates target/release/skibidi-rizz-db
```

A program built this way needs a glibc at least as new as the build machine's.
`packaging/deb.sh` makes the `.deb` from the finished program in `dist`.

On Windows, install Rust and the [Visual Studio Build Tools](https://visualstudio.microsoft.com/downloads/)
with "Desktop development with C++". `cargo build --release` then creates
`target\release\skibidi-rizz-db.exe`, which runs on any 64-bit Windows 10 or 11.

See [tests/README.md](tests/README.md) for testing against real databases.

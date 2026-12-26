# Skibidi Rizz DB 1.0: what it does

The complete list of features for version 1.0. Nothing is added to it before the
release: each item is checked for bugs, security gaps and rough edges.

## A. Connecting and starting
1. Open a SQLite file, a `postgres://` or a `mysql://` URL from the command line
2. Start screen: form for the three engines, pasting a URL, browsing for a file
3. Saved connections: add, edit, remove, reconnect; errors and cancelling
4. Encryption: Prefer, Off, Require, Verify
5. Passwords in the system's password store, moving old ones, plain text only on request
6. Reopening the last database at the start; `--install`, `--uninstall`, `--help`, `--version`
7. Settings file: location, `SKIBIDI_CONFIG_DIR`, damaged or old files, permissions

## B. Looking at tables
1. Grid that fetches only the rows on screen; scrolling, row counts, very large tables
2. Sorting by column
3. Row filter: text in any column, conditions, by cell value; suggestions
4. Choosing and searching columns, column widths
5. Selecting cells and rows, keyboard control, row details
6. Following references to and from other tables
7. Structure view: columns, keys, indexes

## C. Values in and out
1. Showing every data type of the three engines correctly, NULL, long and binary values
2. Copying cells
3. Exporting to CSV and JSON

## D. Changing rows
1. Editing cells, choices, NULL, checks while typing, undoing
2. Adding, duplicating and deleting rows
3. Picking rows with boxes, deleting many or all
4. Save (all or nothing), Discard, conflicts with other users, tables without a key
5. Asking before unsaved changes are lost

## E. Queries
1. Query tabs: running one statement or all, splitting scripts, errors, stopping
2. Results: several statements, sorting, copying, large results
3. SQL suggestions
4. Query history: search, open, run again, clear, what is left out

## F. Databases and the sidebar
1. List and count of databases and schemas, internal ones, switching
2. Creating and deleting databases
3. Table list: tree, search, menu, copying names, refresh
4. Selecting and deleting tables

## G. Making tables
1. Creating tables
2. Changing tables, on SQLite with a rebuild; Show SQL
3. Importing CSV files into a new or an existing table

## H. The window
1. Tabs: preview, pin, close, order, keyboard
2. Reopening tabs with filters, order, hidden columns and position
3. Table finder (Ctrl+P) and all other shortcuts
4. Light and dark, text size, small windows, long names
5. Speed and memory

## I. The release as a whole
1. Security across all parts: SQL quoting, secrets, files, network, dependencies
2. The portable program: requirements, licences, build, documentation

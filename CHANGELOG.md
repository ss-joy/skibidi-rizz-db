# Changelog

## 1.1.1 – 2026-12-30

- Uses much less memory. On Linux, only the driver of the graphics card in use is loaded.
  Should the window not open that way, the program starts again with all drivers;
  `SKIBIDI_ALL_DRIVERS=1` always loads them all.
- Keeps fewer rows with long values and less of SQLite files in memory.

## 1.1.0 – 2026-12-30

- Long values in the row details can be folded. Very long ones start folded.

## 1.0.0 – 2026-12-26

The first release of Skibidi Rizz DB, a fast desktop client for SQLite, PostgreSQL and MySQL.
For Ubuntu and Debian there is a `.deb` to install with a double click. For other Linux
systems it is a single program: download it, make it executable, run it.
For Windows it is a single `.exe` that needs no installation.

### What it does

- **Browse** tables of any size: only the rows on screen are fetched. Sort, filter
  with suggestions, choose columns, and follow references to related rows.
- **Edit** cells and add, duplicate or delete rows. Changes wait until you save, and
  are written all together or not at all (except in MySQL tables without
  transactions, such as MyISAM).
- **Query** with suggestions for tables, columns and keywords, and a searchable history.
- **Create and change** tables, and create and delete databases on PostgreSQL and MySQL.
- **Import** CSV files; **export** to CSV or JSON.
- **Pick up where you left off**: the last database opens again with its tabs.
- **Passwords** are kept in the system's password store.

### Requirements

64-bit Windows 10 or 11, or 64-bit Intel/AMD Linux with glibc 2.31 or later (most systems from 2020 on), a Vulkan
or OpenGL driver, and X11 or XWayland.

### Known limits

- Large PostgreSQL views have no order of their own, so rows can be missing or show up
  twice while scrolling. Sort by a column with different values to prevent that.
- If the network fails during a query or while saving, it can take minutes until Skibidi Rizz DB
  reports it.
- Deleting a row doesn't notice that someone else changed its other values.
- By default, connections are encrypted only when the server supports it. For servers
  across the internet, set **Encryption** to **Verify**.
- Not tested: MariaDB, and passwords in KWallet. The program for Windows is new and less
  tested than the one for Linux. There is no Mac build.

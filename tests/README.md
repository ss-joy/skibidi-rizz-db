# Sample data for the live tests

`cargo test` always runs the unit tests. The tests in `src/db/live_tests.rs`
also need real databases; each one is skipped unless its variable is set.
Use throwaway servers: the scripts create a database called `shop`, and the
MySQL one also creates a user `bob`.

```sh
python3 tests/sample_sqlite.py /tmp/demo.db        # 10 million rows
psql -U postgres -f tests/sample_postgres.sql      # 5 million rows
mysql -u root < tests/sample_mysql.sql             # 1 million rows

export SKIBIDI_TEST_SQLITE=/tmp/demo.db
export SKIBIDI_TEST_POSTGRES=postgres://postgres@127.0.0.1/shop
export SKIBIDI_TEST_MYSQL='mysql://bob:p%40ss%20w0rd@127.0.0.1/shop'
cargo test -- --nocapture                          # prints timings
```

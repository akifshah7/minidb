#!/bin/sh
# Run every tests/sql/*.sql through both sqlite3 and minidb and show any
# difference in what they print. Needs sqlite3 on the PATH.
#   tests/compare.sh          compare
#   tests/compare.sh --save   also save sqlite3's output as the expected output
cd "$(dirname "$0")/.." || exit 1
cargo build --quiet || exit 1
status=0
tmp=$(mktemp -d)
for sql in tests/sql/*.sql; do
  base="${sql%.sql}"
  sqlite3 :memory: < "$sql" > $tmp/expected.out 2> $tmp/expected.err
  ./target/debug/minidb :memory: < "$sql" > $tmp/actual.out 2> $tmp/actual.err
  if diff $tmp/expected.out $tmp/actual.out > /dev/null &&
     diff $tmp/expected.err $tmp/actual.err > /dev/null; then
    echo "same      $sql"
  else
    echo "DIFFERENT $sql"
    diff $tmp/expected.out $tmp/actual.out
    diff $tmp/expected.err $tmp/actual.err
    status=1
  fi
  if [ "$1" = "--save" ]; then
    cp $tmp/expected.out "$base.out"
    cp $tmp/expected.err "$base.err"
  fi
done
exit $status

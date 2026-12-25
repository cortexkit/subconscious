#!/bin/bash
D=$(cargo metadata --format-version 1 --no-deps --locked | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')
cargo build -q --locked -p mcp-stdio-adapter --bins && cargo build -q --locked -p subc-core --bin ck-subc-under-test --features test-support || exit 3
cp "$D/debug/ck-subc-under-test" "$D/debug/service-without-desktop"
export UPDATES_WITHOUT_DESKTOP=$D/debug/service-without-desktop UPDATES_MCP_ADAPTER=$D/debug/ck-mcp-stdio-adapter
T() { cargo test -q --locked -p subc-core --features test-support,subc-daemon/dev-desktop-approval --test updates_with_settings_approval "$@"; }
T --no-run || exit 3
for i in $(seq 12); do
  T -- --ignored --test-threads 3 many_modules > one.log 2>&1; r=$?
  echo "run $i: $r $(date -u +%T) $(grep '^test result' one.log)"
  [ $r = 0 ] || { grep -nE "didn't start|panicked" one.log | head; grep -vE 'route.open refused' one.log | cut -c1-360 | tail -400; exit 1; }
done

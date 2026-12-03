#!/bin/bash

trap "trap - SIGTERM && kill -- -$$" SIGINT SIGTERM EXIT

cargo watch -x build -s 'touch /tmp/.trigger' &
cargo watch -w /tmp/.trigger -d0 -s 'target/debug/rss-funnel server -c ~/.config/rss-funnel-dev/funnel.yaml -w' &

wait


#!/bin/bash
# A stand-in agent: stays alive and prints a line now and then, like an agent mid-task.
if [ "$1" = "--version" ] || [ "$1" = "--help" ]; then
  echo "fake-agent 1.0.0"
  exit 0
fi
n=0
while true; do
  n=$((n + 1))
  echo "working step $n"
  sleep 2
done

#!/usr/bin/env bash

exit_if_error() {
  if [[ "$1" -ne 0 ]]; then
    exit "$1"
  fi
}

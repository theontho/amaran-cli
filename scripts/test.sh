#!/bin/bash
# Create the test storage directory if it doesn't exist
mkdir -p .test-storage

# Run Vitest directly when installed locally to avoid npx startup overhead.
if [ -x "./node_modules/.bin/vitest" ]; then
  exec ./node_modules/.bin/vitest run "$@"
fi
exec npx vitest run "$@"

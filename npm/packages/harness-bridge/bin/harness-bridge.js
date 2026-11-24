#!/usr/bin/env node

import { launch, verifiedPlatformBinary } from "../lib/launcher.js";

try {
  if (process.argv.length === 3 && process.argv[2] === "--print-bin") {
    console.log(verifiedPlatformBinary());
  } else {
    await launch();
  }
} catch (error) {
  const message = error instanceof Error ? error.message : String(error);
  console.error(`harness-bridge: ${message}`);
  process.exit(1);
}

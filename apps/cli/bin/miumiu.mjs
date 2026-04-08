#!/usr/bin/env node
// Minimal ESM launcher that enables tsx and runs the CLI entrypoint.
import 'tsx/esm';
import { fileURLToPath, pathToFileURL } from 'node:url';
import path from 'node:path';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const entry = path.resolve(__dirname, '../src/main.ts');
await import(pathToFileURL(entry).href);


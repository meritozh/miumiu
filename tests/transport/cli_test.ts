import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { parseCliArgs } from "../../src/transport/cli.ts";

describe("parseCliArgs", () => {
  it("parses 'chat' command", () => {
    const parsed = parseCliArgs(["chat"]);
    assertEquals(parsed.command, "chat");
    assertEquals(parsed.subcommand, null);
  });

  it("parses 'service status' subcommand", () => {
    const parsed = parseCliArgs(["service", "status"]);
    assertEquals(parsed.command, "service");
    assertEquals(parsed.subcommand, "status");
  });

  it("parses 'evolution history' subcommand", () => {
    const parsed = parseCliArgs(["evolution", "history"]);
    assertEquals(parsed.command, "evolution");
    assertEquals(parsed.subcommand, "history");
  });

  it("parses 'config' command", () => {
    const parsed = parseCliArgs(["config"]);
    assertEquals(parsed.command, "config");
  });

  it("returns help for empty args", () => {
    const parsed = parseCliArgs([]);
    assertEquals(parsed.command, "help");
  });

  it("returns help for --help flag", () => {
    const parsed = parseCliArgs(["--help"]);
    assertEquals(parsed.command, "help");
  });

  it("parses flags", () => {
    const parsed = parseCliArgs(["chat", "--port", "3141"]);
    assertEquals(parsed.command, "chat");
    assertEquals(parsed.flags.port, "3141");
  });
});

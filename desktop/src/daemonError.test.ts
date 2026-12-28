import { expect, test } from "nsh/test";
import { rpcCode } from "./daemonError";

test("only a structured RPC code can signal a conflict", () => {
  expect(rpcCode({ code: "Conflict", revision: 2 })).toBe("Conflict");
  expect(rpcCode(new Error("Conflict"))).toBe(null);
  expect(rpcCode("NotFound")).toBe(null);
});

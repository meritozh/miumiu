import { expect, test } from "nsh/test";
import { httpStatus, refusalReason } from "./daemonError";

// As crates/miumiu-native formats a refused request (format_http_error).
test("a refused daemon request carries its HTTP status", () => {
  expect(httpStatus(new Error("HTTP 409: the session changed since the preview; preview it again"))).toBe(409);
  expect(httpStatus("HTTP 404: unknown session")).toBe(404);
  expect(httpStatus(new Error("daemon returned HTTP 503 Service Unavailable"))).toBe(503);
  expect(httpStatus(new Error("connection refused"))).toBe(null);
});

test("a refusal's reason is the daemon's text after its status", () => {
  expect(refusalReason(new Error("HTTP 409: the attempt has no answer to keep"))).toBe("the attempt has no answer to keep");
  expect(refusalReason(new Error("connection refused"))).toBe("connection refused");
});

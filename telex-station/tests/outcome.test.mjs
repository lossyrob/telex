import assert from "node:assert/strict";
import test from "node:test";
import { outcome, status } from "../ui/model.ts";

const draft = { source: 7, handle: true };
const receipt = { message_id: 20, thread_id: 10 };
const request = { key: { delivery_id: 7 }, open: true, required: true, role: "to" };
const open = [request];

test("finished without a receipt never means accepted", () => {
  for (const state of [
    "Rejected before acceptance: example",
    "Source already terminal; nothing sent. Confirm an ordinary follow-up to reply.",
  ]) {
    const op = { draft, receipt: null, finished: true, state };
    assert.equal(outcome(op, open).label, "Not sent");
  }
});

test("pending reply and handle distinguishes an unknown send from a missing disposition", () => {
  const pending = {
    draft,
    finished: false,
    receipt: null,
    state: "Not confirmed: interrupted",
  };
  assert.equal(outcome(pending, open).label, "Acceptance unknown");
  const accepted = {
    ...pending,
    receipt,
    state: "Reply/message accepted; completion pending: reply sent / handle pending: interrupted",
  };
  assert.equal(
    outcome(accepted, open).label,
    "Reply accepted · mark done pending",
  );
  assert.equal(status(request, [accepted]), "replied");
  const mismatch = {
    ...accepted,
    state: "Reply/message accepted; completion pending: receipt mismatch",
  };
  assert.equal(
    outcome(mismatch, open).label,
    "Receipt recorded · verification pending",
  );
  assert.equal(status(request, [mismatch]), "needs");
});

test("only the selected delivery determines whether a plain reply is still open", () => {
  const op = {
    draft: { ...draft, handle: false },
    receipt,
    finished: true,
    state: "Accepted",
  };
  assert.equal(outcome(op, open).label, "Reply accepted · still open");
  const other = [{ key: { delivery_id: 8 }, open: true }];
  assert.equal(outcome(op, other).label, "Reply accepted");
});

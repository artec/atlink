import test from "node:test";
import assert from "node:assert/strict";
import { permissionSummaryBytes } from "../src/index.ts";

test("旧摘要保持逐字节兼容，富审批绑定风险、命令、路径和差异", () => {
  const preview = {actionKind:"shell",riskLevel:"medium",commandPreview:"pwd",targetPaths:[]};
  const read = new TextDecoder();
  assert.equal(read.decode(permissionSummaryBytes("pwd")), "pwd");
  const original = permissionSummaryBytes("pwd",preview);
  assert.equal(read.decode(original),'["pwd","shell","medium","pwd",[],null]');
  for (const patch of [{riskLevel:"high"},{actionKind:"other"},{commandPreview:"ls"},
                       {targetPaths:["/@at-project/x"]},{diffSummary:"+"}]) {
    assert.notDeepEqual(permissionSummaryBytes("pwd",{...preview,...patch}), original);
  }
});

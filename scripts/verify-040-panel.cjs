// 通过路由夹具加载真实管理页，绝不连接开发者本机服务。
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { chromium } = require("playwright");

const html = fs.readFileSync(path.resolve(__dirname,"../crates/atlink-cli/assets/manage.html"),"utf8")
  .replace("/*ATLINK_BOOT*/", 'window.ATLINK_BOOT = {demo:false,csrf:"fixture",revision:1};');
const grants = ["产品设计","代码审查"].map((alias,i)=>({
  projectId:"demo-"+i, alias, hostDir:"/demo/project-"+i, isDefault:i===0,
  accessMode:i===0?"ask":"readonly", detailPreview:"strict_summary",
  allowAttachments:i===0,allowRemoteMemory:false,allowRemoteSkills:false,allowArtifacts:false,
}));
const snap = {bound:true,online:true,computer:"开发电脑",version:"0.3.4",revision:1,
  projects:{example:grants[0].hostDir},instances:[{instanceKey:"example",adapterId:"agy",enabled:true,
    actualState:"online",approvalTimeoutSecs:180,grants}]};

test("管理页双项目、默认权限与窄屏",async t=>{
  const browser = await chromium.launch({executablePath:process.env.CHROMIUM_PATH});
  t.after(()=>browser.close());
  const page = await browser.newPage({viewport:{width:1280,height:850}});
  page.setDefaultTimeout(4000);
  const errors=[];
  page.on("pageerror",err=>errors.push(err.message));
  await page.route("**/*",route=>{
    const url=new URL(route.request().url());
    if(url.hostname!=="panel.invalid")return route.abort();
    if(url.pathname==="/")return route.fulfill({contentType:"text/html",body:html});
    return route.fulfill({json:url.pathname==="/snapshot"?snap:{}});
  });
  await page.goto("https://panel.invalid/");
  await page.getByText("项目授权",{exact:true}).filter({visible:true}).first().click();
  const dialog = page.locator("#grant-dialog");
  await dialog.waitFor();
  assert.equal(await dialog.locator(".grant-row").count(),2);
  assert.equal(await dialog.locator("#grant-ttl").inputValue(),"180");
  assert.equal(await dialog.getByLabel("访问权限").last().inputValue(),"readonly");
  for(const label of ["远程记忆","远程技能","导出产物","审批显示差异摘要"])
    for(const input of await dialog.getByLabel(label).all())assert.equal(await input.isChecked(),false);
  assert.equal(await dialog.getByLabel("导出产物").count(),1);
  const skills=dialog.getByLabel("远程技能").first();
  await skills.check();
  const user=dialog.getByLabel("包括用户级技能");
  assert.equal(await user.isChecked(),false);
  await user.check();
  await skills.uncheck();
  assert.equal(await user.count(),0);
  await skills.check();
  assert.equal(await user.isChecked(),false);
  await skills.uncheck();
  for(const width of [1280,375]){
    await page.setViewportSize({width,height:850});
    assert.ok(await dialog.evaluate(el=>el.scrollWidth<=el.clientWidth+1));
    if(process.env.SHOT_DIR)await page.screenshot({path:path.join(process.env.SHOT_DIR,"panel-"+width+".png")});
  }
  assert.deepEqual(errors,[]);
});

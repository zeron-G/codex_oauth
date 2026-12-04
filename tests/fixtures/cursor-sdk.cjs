exports.Cursor = {
  auth: {
    status: async () => ({status: process.env.TEST_LOGIN || "logged-in"}),
    login: async () => ({apiKey: "must-never-appear"}),
  },
  models: {list: async () => [{id: "composer-test"}]},
};
exports.Agent = {create: async ({tools, local, model, systemPrompt}) => {
  if (process.env.CURSOR_API_KEY || local.settingSources.length) throw Error("wrong credentials or settings");
  return {close() {}, send: async prompt => ({
    async *stream() {
      if (prompt === "streaming") {
        for (const text of ["one", "two"]) yield {type: "assistant", message: {content: [{type: "text", text}]}};
      }
    },
    wait: async () => {
    if (prompt === "fail") throw Error("secret-detail-must-not-appear");
    if (!Object.keys(local.customTools).length) {
      if (tools.length) throw Error("ambient tools");
      return {status: "finished", model, result: prompt};
    }
    if (tools.join(",") !== "mcp" || systemPrompt !== "Use my tools") throw Error("bad configuration");
    const lookup = local.customTools.lookup;
    if (lookup.inputSchema.type !== "object") throw Error("missing schema");
    const values = await Promise.all(["one","two"].map(id => lookup.execute({id})));
    return {status: "finished", model, result: values.join("/"),
            usage: {inputTokens: 3, outputTokens: 4, totalTokens: 7}};
  }})};
}};

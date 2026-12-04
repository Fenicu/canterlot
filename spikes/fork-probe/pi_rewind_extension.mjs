// Проба разреза на месте: в RPC такой команды у Pi нет, она есть только у расширения.
export default function (pi) {
  pi.registerCommand("probe-rewind", {
    description: "navigate the session tree",
    handler: async (args, ctx) => {
      await ctx.navigateTree(args.trim());
    },
  });
}

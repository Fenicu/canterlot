/** Смена обёрток при неизменном тексте. Концы выделения считаем независимо:
 * оно может идти назад или начинаться в другом абзаце. */
export function preserveSelection(root: Element, change: () => void): void {
  const selection = root.ownerDocument.getSelection();
  if (!selection || selection.isCollapsed || selection.rangeCount !== 1 ||
      (!root.contains(selection.anchorNode) && !root.contains(selection.focusNode))) {
    change();
    return;
  }

  const endpoint = (node: Node, offset: number) => {
    if (!root.contains(node)) return () => ({ node, offset });
    const prefix = root.ownerDocument.createRange();
    prefix.selectNodeContents(root);
    prefix.setEnd(node, offset);
    const length = prefix.toString().length;
    return () => {
      const walker = root.ownerDocument.createTreeWalker(root, NodeFilter.SHOW_TEXT);
      let rest = length;
      for (let text = walker.nextNode(); text; text = walker.nextNode()) {
        const size = (text as Text).length;
        if (rest <= size) return { node: text, offset: rest };
        rest -= size;
      }
      return null;
    };
  };

  const { anchorNode, anchorOffset, focusNode, focusOffset } = selection;
  const anchor = endpoint(anchorNode!, anchorOffset);
  const focus = endpoint(focusNode!, focusOffset);
  change();
  if (selection.anchorNode === anchorNode && selection.anchorOffset === anchorOffset &&
      selection.focusNode === focusNode && selection.focusOffset === focusOffset) return;
  const a = anchor();
  const f = focus();
  if (a && f) selection.setBaseAndExtent(a.node, a.offset, f.node, f.offset);
}

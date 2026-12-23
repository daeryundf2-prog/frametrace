// The list paints only the rows on screen: scroll through it, as an examiner
// does, until `selector` is there. Resolves to whether it was found.
export const revealInGrid = (page, selector) => page.evaluate(async (sel) => {
  const grid = document.getElementById('recordGrid');
  const painted = () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  for (let top = 0; !grid.querySelector(sel); top += grid.clientHeight / 2) {
    if (top > grid.scrollHeight) return false;
    grid.scrollTop = top;
    await painted();
  }
  return true;
}, selector);

import '@testing-library/jest-dom/vitest';

if (!Element.prototype.scrollIntoView) {
  Element.prototype.scrollIntoView = () => {};
}

// jsdom reports no focused window by default; desktop foreground tests expect yes.
if (!document.hasFocus()) {
  Object.defineProperty(document, 'hasFocus', {
    configurable: true,
    value: () => true,
  });
}

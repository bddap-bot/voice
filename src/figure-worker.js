import { Figure } from './figure.js';

self.onmessage = async ({ data: { module, file } }) => {
  try {
    const still = (await Figure.read(module, file)).still();
    self.postMessage({ still }, still.pages.map(({ bytes }) => bytes));
  } catch (error) { self.postMessage({ fault: error.message }); }
};

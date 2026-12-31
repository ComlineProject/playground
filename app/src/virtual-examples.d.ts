/** The Examples menu, read from the packages at build time (`../examples.ts`). */
declare module "virtual:examples" {
  const examples: import("./examples.ts").Example[];
  export default examples;
}

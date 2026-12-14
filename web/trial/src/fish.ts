// The goldfish, the app's mark (public/goldfish.svg), as a data address: it then shows in the
// floating window too, whose document has no address of its own to fetch a file against.
import svg from '../../../public/goldfish.svg?raw';

export const FISH = `data:image/svg+xml,${encodeURIComponent(svg)}`;

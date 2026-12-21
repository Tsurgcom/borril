import type { TextMeasurer } from "pele";

const chars =
  " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~…–—‘’“”→←↔·×•";

const finlandicaRegular = [
  249, 258, 376, 734, 618, 815, 720, 211, 477, 477, 474, 607, 273, 331, 257,
  465, 800, 454, 605, 644, 617, 624, 675, 638, 661, 675, 257, 273, 604, 604,
  604, 588, 806, 673, 690, 653, 742, 630, 600, 765, 732, 273, 455, 653, 561,
  867, 745, 795, 669, 795, 687, 618, 586, 707, 665, 947, 688, 703, 591, 462,
  465, 462, 466, 550, 600, 559, 639, 533, 639, 589, 355, 639, 593, 249, 260,
  539, 249, 906, 593, 631, 639, 639, 385, 552, 374, 593, 532, 779, 506, 552,
  498, 522, 372, 522, 604, 668, 545, 717, 228, 228, 390, 390, 600, 600, 600,
  257, 604, 355,
];

const finlandicaBold = [
  286, 301, 442, 793, 641, 857, 760, 232, 480, 480, 510, 620, 305, 346, 289,
  476, 806, 500, 619, 654, 645, 638, 668, 655, 680, 668, 289, 305, 604, 604,
  604, 598, 842, 721, 714, 658, 767, 647, 621, 769, 762, 314, 492, 697, 582,
  906, 784, 811, 705, 811, 717, 641, 622, 732, 706, 963, 740, 718, 619, 514,
  476, 514, 504, 550, 600, 589, 667, 542, 664, 610, 407, 667, 627, 286, 294,
  585, 286, 942, 627, 658, 667, 667, 423, 579, 421, 627, 570, 801, 557, 587,
  513, 583, 415, 583, 604, 804, 589, 761, 263, 263, 472, 472, 600, 600, 600,
  289, 604, 385,
];

const unitsPerEm = 1000;
const jetbrainsMonoAdvance = 600;
const unknownAdvance = 600;
const bold = 1;
const mono = 4;

const index = new Map([...chars].map((char, i) => [char, i]));

export const siteFontMeasurer: TextMeasurer = {
  width(text, size, style) {
    if (style & mono)
      return ([...text].length * jetbrainsMonoAdvance * size) / unitsPerEm;
    const widths = style & bold ? finlandicaBold : finlandicaRegular;
    let units = 0;
    for (const char of text) {
      const i = index.get(char);
      units += i === undefined ? unknownAdvance : widths[i];
    }
    return (units * size) / unitsPerEm;
  },
};

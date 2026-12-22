const levels = [1, 0.9, 0.8, 0.71, 0.63, 0.56, 0.5, 0.45];
const least = 0.45;

export class Quality {
  sharpness = 1;
  private most = Number.POSITIVE_INFINITY;
  private power = Number.POSITIVE_INFINITY;
  private pace = 1000 / 60;
  private slow = 0;
  private good = 0;
  private patience = 90;
  private easy = 0;

  start(power: number) {
    if (power === Number.POSITIVE_INFINITY) return;
    this.pace = 1000 / 30;
    this.most = power;
    this.power = power;
  }

  suit(load: number) {
    const most = Math.sqrt(this.power / load);
    const fitting = levels.find((level) => level <= most) ?? least;
    this.easy = fitting > this.sharpness ? this.easy + 1 : 0;
    if (fitting < this.sharpness || this.easy > 20) this.sharpness = fitting;
  }

  judge(interval: number, load: number) {
    if (interval > 200) return;
    const { pace } = this;
    if (interval <= pace * 1.4) {
      this.slow = Math.max(0, this.slow - 0.5);
      this.good += 1;
      if (this.good < this.patience) return;
      this.good = 0;
      this.power = Math.min(this.most, this.power * 1.25);
      return;
    }
    this.good = 0;
    this.slow += interval > pace * 2.7 ? 4 : 1;
    if (this.slow <= 10) return;
    this.slow = 0;
    this.patience *= 2;
    const used = load * this.sharpness ** 2;
    this.power = Math.max(load * least ** 2, used * 0.75);
  }
}

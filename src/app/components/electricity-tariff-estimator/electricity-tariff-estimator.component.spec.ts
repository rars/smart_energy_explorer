import { type Mocked, beforeEach, describe, expect, it, vi } from 'vitest';

import { ComponentFixture, TestBed } from '@angular/core/testing';

import { of } from 'rxjs';

import { DateService } from '../../services/date/date.service';
import { ErrorService } from '../../services/error/error.service';
import { FormControlService } from '../../services/form-control/form-control.service';
import { ElectricityTariffEstimatorComponent } from './electricity-tariff-estimator.component';

describe('ElectricityTariffEstimatorComponent', () => {
  let component: ElectricityTariffEstimatorComponent;
  let fixture: ComponentFixture<ElectricityTariffEstimatorComponent>;

  let dateServiceMock: Partial<Mocked<DateService>>;
  let errorServiceMock: Partial<Mocked<ErrorService>>;
  let formControlServiceMock: Partial<Mocked<FormControlService>>;

  const mockToday = new Date('2026-12-01T00:00:00.000Z');
  const mockNextWeek = new Date('2026-12-08T00:00:00.000Z');

  const mockDateRange = {
    startDate: new Date('2026-11-10T00:00:00.000Z'),
    endDate: new Date('2026-11-20T00:00:00.000Z'),
  };

  beforeEach(async () => {
    vi.clearAllMocks();

    dateServiceMock = {
      startOfToday: vi.fn().mockReturnValue(mockToday),
      addDays: vi.fn().mockReturnValue(mockNextWeek),
      formatISODate: vi.fn((d: Date) => d.toISOString().slice(0, 10)),
    };

    errorServiceMock = {
      showError: vi.fn(),
    };

    formControlServiceMock = {
      getDateRange: vi.fn(),
    };

    formControlServiceMock.getDateRange?.mockReturnValue(
      of([mockDateRange.startDate, mockDateRange.endDate]),
    );

    await TestBed.configureTestingModule({
      imports: [ElectricityTariffEstimatorComponent],
      providers: [
        { provide: DateService, useValue: dateServiceMock },
        { provide: ErrorService, useValue: errorServiceMock },
        { provide: FormControlService, useValue: formControlServiceMock },
      ],
    }).compileComponents();

    fixture = TestBed.createComponent(ElectricityTariffEstimatorComponent);
    component = fixture.componentInstance;
    fixture.detectChanges();
  });

  it('should create', () => {
    expect(component).toBeTruthy();
  });

  it('formats explicit start and end dates from formControlService', () => {
    const { startDate, endDate } = component.dates();

    expect(startDate).toEqual(mockDateRange.startDate);
    expect(endDate).toEqual(mockDateRange.endDate);
  });

  it('formats time from num minutes past midnight', () => {
    expect(component.timeFor(136)).toEqual('02:16');
  });

  it('formats day of week from day of week number', () => {
    for (let [num, str] of [
      [0, 'Sunday'],
      [1, 'Monday'],
      [2, 'Tuesday'],
      [3, 'Wednesday'],
      [4, 'Thursday'],
      [5, 'Friday'],
      [6, 'Saturday'],
    ] as [number, string][]) {
      expect(component.formatDayOfWeek(num)).toEqual(str);
    }
  });

  it('formats rate label as expected without a day of week set', () => {
    expect(
      component.formatRateLabel({
        startMinutes: 136,
        endMinutes: 255,
        dayOfWeek: null,
      }),
    ).toBe('02:16-04:15');
  });

  it('formats rate label as expected with a day of week set', () => {
    expect(
      component.formatRateLabel({
        startMinutes: 136,
        endMinutes: 255,
        dayOfWeek: 0,
      }),
    ).toBe('02:16-04:15, Sunday');
  });

  it('formats no rate label as "All other times"', () => {
    expect(component.formatRateLabel(undefined)).toBe('All other times');
  });
});

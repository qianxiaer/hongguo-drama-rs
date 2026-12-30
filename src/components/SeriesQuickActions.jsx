import React, { useEffect, useState } from 'react';
import { t, useLanguage } from '../i18n';
import { readLocalLibrary, saveLocalSeries, subscribeLocalLibrary } from '../localLibrary';

export default function SeriesQuickActions({
  seriesId,
  title = '',
  cover = '',
  showLocalFavorite = true,
  size = 'sm',
  className = '',
  onFeedback,
}) {
  useLanguage();
  const id = String(seriesId || '').trim();
  const [library, setLibrary] = useState(readLocalLibrary);

  useEffect(() => subscribeLocalLibrary(setLibrary), []);

  if (!id || !showLocalFavorite) return null;

  const localFavorite = library.items.some(item => String(item.id) === id && item.favorite);
  const sizeClass = size === 'sm' ? ' btn-sm' : '';

  const toggleLocalFavorite = () => {
    const next = !localFavorite;
    setLibrary(saveLocalSeries({ id, title: title || `剧集 ${id}`, cover, favorite: next }));
    onFeedback?.(next ? t('已收藏到本机') : t('已取消本机收藏'), 'success');
  };

  return (
    <div className={`series-quick-actions ${className}`.trim()}>
      <button
        type="button"
        className={`btn${sizeClass} ${localFavorite ? 'community-favorited' : 'btn-outline'}`}
        aria-pressed={localFavorite}
        onClick={toggleLocalFavorite}
      >
        {t(localFavorite ? '已收藏' : '收藏')}
      </button>
    </div>
  );
}
